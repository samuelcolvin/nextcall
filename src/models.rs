//! Checksummed model downloads from Hugging Face, shared by speech output
//! ([`crate::phonon`]) and call transcription ([`crate::stt`] and the `speakrs` crate).
//!
//! Every file is pinned to a commit and checked against the SHA-256s embedded
//! from `checksums.txt`, so a changed or compromised repo can't swap a model.

use anyhow::{Context, Result as AnyhowResult, anyhow, bail};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tracing::info;

use crate::config;

/// SHA-256 per `<repo>/<file>` for every pinned model revision.
pub static CHECKSUMS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    include_str!("checksums.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once("  ").map(|(sha, path)| (path, sha)))
        .collect()
});

/// A model that is a whole folder of files (compiled Core ML bundles), as
/// opposed to Phonon's few named ones. Its file list is whatever
/// `checksums.txt` holds for the repo.
pub struct ModelRepo {
    repo: &'static str,
    revision: &'static str,
}

/// Speaker separation models for the `speakrs` crate (273 MB). The revision must
/// be the one the crate version expects (`speakrs::models::MODEL_REVISION`).
pub const SPEAKRS: ModelRepo = ModelRepo {
    repo: "avencera/speakrs-models",
    revision: "67f963b6a1d94fcd4678948237b3cc8bd69bf1d8",
};

/// Cohere Transcribe 2 Nano, 8-bit, converted to Core ML (454 MB).
pub const COHERE: ModelRepo = ModelRepo {
    repo: "FluidInference/cohere-transcribe-2.0-nano-coreml",
    revision: "e7abe35295a4d6e7cea3d8c81655f7223f10b31f",
};

/// Held while downloading call models, so startup and a finished call never
/// fetch the same files at once.
static DOWNLOAD_LOCK: Mutex<()> = Mutex::new(());

impl ModelRepo {
    /// Where the files are cached. macOS may purge this folder; we'd download again.
    pub fn dir(&self) -> AnyhowResult<PathBuf> {
        Ok(PathBuf::from(config::home()?)
            .join("Library/Caches/nextcall/models")
            .join(self.repo.replace('/', "--"))
            .join(self.revision))
    }

    /// Paths of the files within the repo.
    fn files(&self) -> impl Iterator<Item = &'static str> {
        let repo = self.repo;
        CHECKSUMS
            .keys()
            .filter_map(move |path| path.strip_prefix(repo)?.strip_prefix('/'))
    }

    /// Downloads whatever isn't cached yet and returns the folder. Blocks, for
    /// minutes the first time; returns at once when everything is there.
    pub fn ensure(&self) -> AnyhowResult<PathBuf> {
        // a poisoned lock only means another download panicked: carry on
        let _guard = DOWNLOAD_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = self.dir()?;
        for file in self.files() {
            fetch(self.repo, self.revision, file, &dir.join(file))?;
        }
        Ok(dir)
    }
}

/// Downloads `file` from `repo` at `revision` to `dest` unless it's already
/// there, via a `.part` file renamed on success, so an interrupted download never
/// looks complete. The SHA-256 is checked while streaming; on a mismatch the file
/// is deleted. Anonymous: a stale HF token would 401.
pub fn fetch(repo: &str, revision: &str, file: &str, dest: &Path) -> AnyhowResult<()> {
    if dest.exists() {
        return Ok(());
    }
    let expected = CHECKSUMS
        .get(format!("{repo}/{file}").as_str())
        .ok_or_else(|| anyhow!("no checksum for {repo}/{file}"))?;
    let url = format!("https://huggingface.co/{repo}/resolve/{revision}/{file}");
    info!("downloading {url}");
    let start = Instant::now();
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_mins(30))
        .build()?;
    let mut response = client.get(&url).send()?.error_for_status()?;
    let part = dest.with_extension("part");
    let mut out = HashingWriter {
        inner: fs::File::create(&part)?,
        hasher: Sha256::new(),
    };
    let bytes = response.copy_to(&mut out)?;
    let actual = hex(&out.hasher.finalize());
    drop(out.inner);
    if actual != *expected {
        let _ = fs::remove_file(&part);
        bail!("checksum mismatch for {file}: expected sha256 {expected}, got {actual}");
    }
    fs::rename(&part, dest)?;
    info!(
        "downloaded {file}: {:.1} MB in {:.1?}",
        bytes as f64 / 1e6,
        start.elapsed()
    );
    Ok(())
}

/// Writes through to `inner` while hashing everything written.
struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Lowercase hex encoding, as `shasum` prints.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use speakrs::{ExecutionMode, models};

    /// Both call models have files listed, and the pinned revision is the one
    /// the `speakrs` crate was built for.
    #[test]
    fn call_models_have_checksums() {
        assert_eq!(COHERE.files().count(), 16);
        assert!(COHERE.files().any(|f| f == "q8/vocab.json"));
        assert_eq!(SPEAKRS.revision, models::MODEL_REVISION);
        for file in models::required_model_files(ExecutionMode::CoreMl) {
            assert!(SPEAKRS.files().any(|f| f == file), "{file}");
        }
    }

    /// The writer hashes exactly what it writes.
    #[test]
    fn hashing_writer() {
        let mut w = HashingWriter {
            inner: Vec::new(),
            hasher: Sha256::new(),
        };
        w.write_all(b"abc").unwrap();
        assert_eq!(w.inner, b"abc");
        assert_eq!(
            hex(&w.hasher.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}

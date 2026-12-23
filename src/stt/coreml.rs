//! Minimal safe-ish wrapper over Core ML via `objc2-core-ml`: load a compiled
//! `.mlmodelc`, build `MLMultiArray` inputs, run a synchronous prediction.
//!
//! Core ML's Objective-C API is synchronous and thread-safe for prediction, so
//! no Swift and no async runtime is involved. Foot-gun: Core ML returns
//! autoreleased objects; callers in a loop must wrap each iteration in
//! [`objc2::rc::autoreleasepool`] or IOSurface-backed outputs pile up.

use std::path::Path;
use std::{ptr, slice};

use anyhow::{Context, Result, anyhow, bail};
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_core_ml::{
    MLComputeUnits, MLDictionaryFeatureProvider, MLFeatureProvider, MLFeatureValue, MLModel, MLModelConfiguration,
    MLMultiArray, MLMultiArrayDataType,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSString, NSURL};

/// A loaded Core ML model. Loading compiles it for the chosen compute units,
/// which is slow the first time (seconds); Core ML caches the result per OS build.
pub struct Model {
    model: Retained<MLModel>,
}

impl Model {
    /// Load a compiled `.mlmodelc` directory.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.is_dir() {
            bail!("model not found: {}", path.display());
        }
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        // SAFETY: the URL is a compiled model that exists, checked above, and the
        // configuration is only changed here, before use
        let model = unsafe {
            let config = MLModelConfiguration::new();
            // CPU + Neural Engine: fast, and leaves the GPU free during a call
            config.setComputeUnits(MLComputeUnits::CPUAndNeuralEngine);
            MLModel::modelWithContentsOfURL_configuration_error(&url, &config)
        }
        .map_err(ns_error)
        .with_context(|| format!("loading {}", path.display()))?;
        Ok(Self { model })
    }

    /// Run one synchronous prediction with named multi-array inputs.
    pub fn predict(&self, inputs: &[(&str, &MLMultiArray)]) -> Result<Outputs> {
        let keys: Vec<Retained<NSString>> = inputs.iter().map(|(name, _)| NSString::from_str(name)).collect();
        let values: Vec<Retained<MLFeatureValue>> = inputs
            .iter()
            // SAFETY: wraps a valid array, which the value retains
            .map(|(_, array)| unsafe { MLFeatureValue::featureValueWithMultiArray(array) })
            .collect();
        let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
        let value_refs: Vec<&AnyObject> = values.iter().map(AsRef::as_ref).collect();
        let dict: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(&key_refs, &value_refs);
        // SAFETY: every value in the dictionary is an MLFeatureValue, as required
        let provider = unsafe {
            MLDictionaryFeatureProvider::initWithDictionary_error(MLDictionaryFeatureProvider::alloc(), &dict)
        }
        .map_err(ns_error)?;
        let provider = ProtocolObject::from_ref(&*provider);
        // SAFETY: the model and provider are valid; Core ML checks the inputs and
        // returns an error if they do not fit the model
        let out = unsafe { self.model.predictionFromFeatures_error(provider) }.map_err(ns_error)?;
        Ok(Outputs(out))
    }
}

/// The feature provider a prediction returned.
pub struct Outputs(Retained<ProtocolObject<dyn MLFeatureProvider>>);

impl Outputs {
    /// A multi-array output by name.
    pub fn array(&self, name: &str) -> Result<Retained<MLMultiArray>> {
        // SAFETY: only reads from a valid provider; a missing name gives None
        unsafe { self.0.featureValueForName(&NSString::from_str(name)) }
            // SAFETY: only reads; a value of another type gives None
            .and_then(|v| unsafe { v.multiArrayValue() })
            .ok_or_else(|| anyhow!("model output {name:?} missing or not a multi-array"))
    }
}

/// A new zero-filled, densely packed multi-array.
#[expect(deprecated, reason = "`dataPointer`: the block-based accessors add nothing here")]
pub fn new_array(shape: &[usize], dtype: MLMultiArrayDataType) -> Result<Retained<MLMultiArray>> {
    let dims: Vec<Retained<NSNumber>> = shape.iter().map(|&d| NSNumber::new_usize(d)).collect();
    let shape = NSArray::from_retained_slice(&dims);
    // SAFETY: a newly allocated object; an unsupported shape returns an error
    let array = unsafe { MLMultiArray::initWithShape_dataType_error(MLMultiArray::alloc(), &shape, dtype) }
        .map_err(ns_error)?;
    let bytes = element_size(dtype)? * shape_len(&array);
    // SAFETY: a new array is densely packed, so it owns exactly `bytes` bytes,
    // and nothing else refers to it yet
    unsafe { ptr::write_bytes(array.dataPointer().as_ptr().cast::<u8>(), 0, bytes) };
    Ok(array)
}

/// Mutable view of a contiguous multi-array we created, as `T` elements.
///
/// # Safety
/// `T` must match the array's data type, the array must be densely packed
/// (true for [`new_array`]), and no other view of it may be alive.
#[expect(
    deprecated,
    clippy::mut_from_ref,
    reason = "MLMultiArray is interior-mutable, see Safety; `dataPointer` as in `new_array`"
)]
pub unsafe fn as_mut_slice<T>(array: &MLMultiArray) -> &mut [T] {
    let len = shape_len(array);
    // SAFETY: the caller guarantees the type, the packing and that it is unshared
    unsafe { slice::from_raw_parts_mut(array.dataPointer().as_ptr().cast::<T>(), len) }
}

/// Read-only view of a multi-array as `T` elements, e.g. a model's logits.
///
/// # Safety
/// `T` must match the array's data type and the array must be densely packed.
#[expect(deprecated, reason = "`dataPointer`, as in `new_array`")]
pub unsafe fn as_slice<T>(array: &MLMultiArray) -> &[T] {
    let len = shape_len(array);
    // SAFETY: the caller guarantees the type and the packing
    unsafe { slice::from_raw_parts(array.dataPointer().as_ptr().cast::<T>(), len) }
}

/// The number of elements in `array`.
fn shape_len(array: &MLMultiArray) -> usize {
    // SAFETY: only reads a property
    usize::try_from(unsafe { array.count() }).unwrap_or(0)
}

fn element_size(dtype: MLMultiArrayDataType) -> Result<usize> {
    Ok(match dtype {
        MLMultiArrayDataType::Float32 | MLMultiArrayDataType::Int32 => 4,
        MLMultiArrayDataType::Float16 => 2,
        MLMultiArrayDataType::Float64 => 8,
        other => bail!("unsupported multi-array data type {other:?}"),
    })
}

#[expect(clippy::needless_pass_by_value, reason = "passed to `map_err`")]
fn ns_error(err: Retained<NSError>) -> anyhow::Error {
    anyhow!("Core ML: {}", err.localizedDescription())
}

.DEFAULT_GOAL := all

# using pip install cargo (via maturin via pip) doesn't get the tty handle
# so doesn't render color without some help
export CARGO_TERM_COLOR=$(shell (test -t 0 && echo "always") || echo "auto")

# Where `make install` puts the app. Override with `make install PREFIX=~/Applications`.
PREFIX := /Applications

.PHONY: install  ## Build and install Nextcall.app to $(PREFIX)
install:
	./build.sh dist
	@pkill -f "$(PREFIX)/Nextcall.app/Contents/MacOS/nextcall" 2>/dev/null || true
	@mkdir -p $(PREFIX)
	rm -rf $(PREFIX)/Nextcall.app
	mv Nextcall.app $(PREFIX)/Nextcall.app
	@echo "Installed $(PREFIX)/Nextcall.app — launch with: open $(PREFIX)/Nextcall.app"

.PHONY: dev  ## Build and run the dev app in the foreground (logs to terminal, Ctrl-C to quit)
dev:
	./dev.sh

.PHONY: install-hooks  ## Install the git hooks in .pre-commit-config.yaml with prek
install-hooks:
	uvx prek install --install-hooks

.PHONY: signing-cert  ## Create the local signing certificate (once per Mac), so macOS remembers permissions
signing-cert:
	./signing-cert.sh

.PHONY: format  ## Format the Rust code
format:
	cargo fmt

.PHONY: lint  ## Check formatting, lint with clippy, and check the dependencies with cargo-deny
lint:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo deny check

.PHONY: test  ## Run the tests
test:
	cargo test

.PHONY: all  ## Format, then run the checks CI runs
all: format lint test

.PHONY: help  ## Display this message
help:
	@grep -E \
		'^.PHONY: .*?## .*$$' $(MAKEFILE_LIST) | \
		sort | \
		awk 'BEGIN {FS = ".PHONY: |## "}; {printf "\033[36m%-19s\033[0m %s\n", $$2, $$3}'

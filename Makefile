.PHONY: help check fmt fmt-check lint test doc build release deb rpm appimage install uninstall verify brand-check validate-desktop clean

CARGO ?= cargo

help:
	@echo "Snapshotty developer targets:"
	@echo "  make check            Run fmt-check, brand-check, desktop/AppStream validation, lint, test, doc"
	@echo "  make fmt              Format all Rust crates with rustfmt"
	@echo "  make fmt-check        Check formatting without modifying files"
	@echo "  make lint             Run cargo clippy with -D warnings"
	@echo "  make test             Run the full workspace test suite"
	@echo "  make doc              Build workspace docs with -D warnings"
	@echo "  make build            Build debug binaries"
	@echo "  make release          Build optimized release binaries (snapshotty, snapshotty-app)"
	@echo "  make deb              Build Debian package (.deb) via cargo-deb"
	@echo "  make install          Install locally for the current user (~/.local)"
	@echo "  make uninstall        Uninstall user-local installation"
	@echo "  make verify           Run live desktop & CLI/IPC/MCP parity verification"
	@echo "  make brand-check      Run brand cleanliness check"
	@echo "  make validate-desktop Validate .desktop and AppStream metainfo files"
	@echo "  make test-extension   Run the GNOME extension's gjs tests (needs gjs + dbus-run-session)"
	@echo "  make clean            Clean Cargo build artifacts"

check: fmt-check brand-check validate-desktop lint test doc

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

lint:
	$(CARGO) clippy --workspace --all-targets --locked -- -D warnings

test:
	$(CARGO) test --workspace --locked

doc:
	RUSTDOCFLAGS="-D warnings" $(CARGO) doc --workspace --no-deps --locked

build:
	$(CARGO) build --workspace

release:
	$(CARGO) build --release --locked -p snapshotty-cli -p snapshotty-app

deb: release
	$(CARGO) deb -p snapshotty-app --no-build

rpm: release
	$(CARGO) generate-rpm -p crates/snapshotty-app

appimage: release
	bash scripts/package-appimage.sh

install:
	./scripts/install-local.sh

uninstall:
	./scripts/uninstall-local.sh

verify:
	bash scripts/verify-parity.sh

brand-check:
	bash scripts/check-brand-cleanliness.sh

test-extension:
	dbus-run-session -- gjs -m gnome-extension/tests/auth_test.js
	dbus-run-session -- gjs -m gnome-extension/tests/bridge_pattern_test.js
	dbus-run-session -- gjs -m gnome-extension/tests/capture_test.js

validate-desktop:
	desktop-file-validate packaging/snapshotty.desktop packaging/snapshotty-autostart.desktop
	appstreamcli validate --no-net packaging/app.snapshotty.Snapshotty.metainfo.xml

clean:
	$(CARGO) clean

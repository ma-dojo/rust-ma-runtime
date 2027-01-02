BINARY				:= ma
CARGO    			:= cargo
RELEASE  			:= target/release/$(BINARY)
DEBUG    			:= target/debug/$(BINARY)
CLIPPY_STRICT := --all-targets --all-features -- -D warnings -W clippy::pedantic -W clippy::nursery
WASM_TARGET		?= wasm32-unknown-unknown
SRCS					:= Cargo.toml Cargo.lock src/i18n.yaml $(shell find src -name '*.rs')
PREFIX   			?= /usr/bin
PUBLISH_SH    := .publish.sh
RUN_ARGS			?=
DOCKER			?= docker
DOCKER_COMPOSE	?= docker compose
DOCKER_IMAGE	?= bahner/ma
DOCKER_TAG		?= latest
VERSION			?=
DEB_CHANGED_BY	:= $(shell if [ -n "$$DEBFULLNAME" ] && [ -n "$$DEBEMAIL" ]; then printf '%s <%s>' "$$DEBFULLNAME" "$$DEBEMAIL"; else printf '%s' 'ma maintainers <maintainers@ma.invalid>'; fi)
DEBSIGN_KEYID	?=
DEB_SIGN_ARGS	:= $(if $(DEBSIGN_KEYID),-k$(DEBSIGN_KEYID))
# Target Debian architecture, e.g. `make deb DEB_ARCH=arm64`. Empty builds natively.
DEB_ARCH		?=
DEB_ARCH_ARGS	:= $(if $(DEB_ARCH),-a$(DEB_ARCH))

.PHONY: all check-version clean deb distclean docker docker-image docker-push fmt-check install lint publish release test audit toolchain

all: $(BINARY)

lint:
	$(CARGO) clippy -- -D warnings
	$(CARGO) fmt --check
	mdl *.md

# CI always installs the latest stable Rust. A local stable that lags behind
# silently misses newly added clippy lints, so refresh it before the checks.
toolchain:
	@if command -v rustup >/dev/null 2>&1; then \
		rustup update stable --no-self-update; \
		rustup target add --toolchain stable $(WASM_TARGET); \
	else \
		echo "warning: rustup not found; cannot confirm the toolchain matches CI" >&2; \
	fi

# Mirrors .github/workflows/ci.yml: the build/test matrix plus the clippy/fmt
# job, so a green `make test` means a green CI run.
test: toolchain audit fmt-check
	$(CARGO) clippy $(CLIPPY_STRICT)
	$(CARGO) test --all-features

audit:
	$(CARGO) audit --deny warnings

fmt-check:
	$(CARGO) fmt --check

# dpkg-buildpackage -nc never cleans, and debhelper appends to debian/files on
# every run. Without clearing it, entries from earlier versions accumulate and
# dpkg-genchanges fails once their artefacts have been removed from the parent
# directory (cannot fstat ../ma-runtime_<old>_amd64.buildinfo).
deb:
	rm -f debian/files
	dpkg-buildpackage -b -nc -d $(DEB_ARCH_ARGS) $(DEB_SIGN_ARGS) --changed-by="$(DEB_CHANGED_BY)"

docker:
	$(DOCKER_COMPOSE) up

docker-image:
	$(DOCKER) build --tag $(DOCKER_IMAGE):$(DOCKER_TAG) .

docker-push: docker-image
	$(DOCKER) push $(DOCKER_IMAGE):$(DOCKER_TAG)

# Publish all i18n/*.ftl files to IPFS and write the resulting CIDs to
# src/i18n.yaml.  Requires `ipfs` (Kubo) and `jq` to be available.
# This file is a build input: `make install` will rebuild the binary
# whenever any FTL file changes.
src/i18n.yaml: $(wildcard i18n/*.ftl)
	@set -e; \
	dag='{}'; \
	for f in i18n/*.ftl; do \
		code=$$(basename $$f .ftl); \
		cid=$$(ipfs add -q --cid-version 1 "$$f"); \
		dag=$$(printf '%s' "$$dag" | jq --arg k "$$code" --arg v "$$cid" '. + {($$k): {"/": $$v}}'); \
	done; \
	lang_cid=$$(printf '%s' "$$dag" | ipfs dag put --input-codec dag-json --store-codec dag-cbor); \
	{ \
		printf 'i18n_cid: %s\n' "$$lang_cid"; \
		printf 'langs:\n'; \
		printf '%s' "$$dag" | jq -r 'to_entries[] | "  " + .key + ": " + .value["/"]'; \
	} > src/i18n.yaml; \
	echo "Written src/i18n.yaml (i18n_cid=$$lang_cid)"

$(RELEASE): $(SRCS)
	$(CARGO) build --release

clean:
	$(CARGO) clean

install: $(RELEASE)
	sudo mkdir -p $(PREFIX)
	sudo install -m 0755 $(RELEASE) $(PREFIX)/$(BINARY)

publish: $(RELEASE)
	test -f $(PUBLISH_SH) && bash $(PUBLISH_SH)

# debian/changelog is the Debian package version source. `cargo release`
# bumps Cargo.toml itself, so the version the release will produce is worked
# out from the current crate version and VERSION, and debian/changelog must
# already name it: 0.8.0 was tagged while the changelog still said 0.7.20.
check-version:
	@test -n "$(VERSION)" || { echo "VERSION is required (patch, minor, major, or x.y.z)" >&2; exit 2; }
	@crate_version=$$($(CARGO) pkgid | cut -d@ -f2); \
	set -- $$(printf '%s' "$$crate_version" | tr . ' '); \
	major=$$1 minor=$$2 patch=$$3; \
	case "$(VERSION)" in \
		major) expected=$$((major + 1)).0.0 ;; \
		minor) expected=$$major.$$((minor + 1)).0 ;; \
		patch) expected=$$major.$$minor.$$((patch + 1)) ;; \
		[0-9]*.[0-9]*.[0-9]*) expected="$(VERSION)" ;; \
		*) echo "VERSION must be patch, minor, major, or x.y.z (got '$(VERSION)')" >&2; exit 2 ;; \
	esac; \
	deb_version=$$(dpkg-parsechangelog -S Version); \
	if [ "$$deb_version" != "$$expected" ]; then \
		echo "debian/changelog is $$deb_version, but $(VERSION) from $$crate_version releases $$expected; bump debian/changelog first" >&2; \
		exit 2; \
	fi

release: check-version
	cargo release $(VERSION) --no-publish --execute

distclean: clean
	rm -rf target
	rm -rf Cargo.lock src/i18n.yaml

# Workspace build, verification, and container image targets.

CARGO_BIN_DIR := $(or $(CARGO_HOME),$(HOME)/.cargo)/bin
export PATH := $(CARGO_BIN_DIR):$(PATH)

CONTAINER_ENGINE ?= podman
IMAGE ?= localhost/ryd:latest
CONTAINER_NAME ?= ryd
CONTAINER_VOLUME ?= ryd-data
KUBECONFIG_OUT ?= kubeconfig.yaml
IGNOREFILE_FLAG := $(if $(findstring podman,$(CONTAINER_ENGINE)),--ignorefile container/.dockerignore,)
MODULES_MOUNT := $(if $(wildcard /lib/modules),-v /lib/modules:/lib/modules:ro,)

.PHONY: help build macos-release fmt fmt-check lint test test-doc policy deny check \
	image dev-image image-source container-run container-stop kubeconfig \
	conformance clean

help:
	@printf '%s\n' \
		"Usage: make <target>" \
		"" \
		"Workspace targets:" \
		"  build          Build ryd and rydctl" \
		"  macos-release  Build macOS ryd and rydctl binaries with the VM in rydctl" \
		"  fmt            Format all workspace Rust sources" \
		"  fmt-check      Check formatting without modifying files" \
		"  lint           Run workspace Clippy lints" \
		"  test           Run nextest CI suite" \
		"  test-doc       Run workspace documentation tests" \
		"  policy         Run repository language policy check" \
		"  deny           Run cargo-deny advisories, bans, licenses, and sources checks" \
		"  check          Run all pre-push verification gates" \
		"  clean          Remove build and dist artifacts" \
		"" \
		"Container targets:" \
		"  image          Build runtime image from incremental host musl binary (container/dev-image.sh)" \
		"  image-source   Compile ryd inside container and build runtime image (container/Dockerfile.source)" \
		"  container-run  Start privileged ryd container in the background" \
		"  container-stop Stop and remove the running ryd container" \
		"  kubeconfig     Write $(KUBECONFIG_OUT) from the running container" \
		"  conformance    Run ignored conformance probe suite against $(IMAGE)"

build:
	CARGO_PROFILE_DEV_CODEGEN_BACKEND=llvm cargo build --locked -p ryd -p rydctl

macos-release:
	cargo build --locked --profile dist -p ryd -p rydctl
	mkdir -p dist/macos
	cp target/dist/ryd dist/macos/ryd
	cp target/dist/rydctl dist/macos/rydctl

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt-check

lint:
	cargo lint

test:
	CI=1 NEXTEST_SHOW_PROGRESS=none NEXTEST_HIDE_PROGRESS_BAR=1 NEXTEST_NO_INPUT_HANDLER=1 cargo test-ci

test-doc:
	cargo test --locked --workspace --doc --all-features

policy:
	cargo run --locked -p ryd-dev --bin ryd-language-policy

deny:
	cargo deny check

check: fmt-check lint test test-doc policy deny

image dev-image:
	CONTAINER_ENGINE=$(CONTAINER_ENGINE) IMAGE=$(IMAGE) ./container/dev-image.sh

image-source:
	$(CONTAINER_ENGINE) build $(IGNOREFILE_FLAG) -f container/Dockerfile.source -t $(IMAGE) .

container-run:
	$(CONTAINER_ENGINE) run -d --privileged \
		--hostname ryd \
		--security-opt seccomp=unconfined \
		--tmpfs /tmp --tmpfs /run \
		$(MODULES_MOUNT) \
		-v $(CONTAINER_VOLUME):/var/lib/ryd \
		-p 6443:6443 \
		--name $(CONTAINER_NAME) \
		$(IMAGE)

container-stop:
	-$(CONTAINER_ENGINE) stop $(CONTAINER_NAME)
	-$(CONTAINER_ENGINE) rm $(CONTAINER_NAME)

kubeconfig:
	$(CONTAINER_ENGINE) exec $(CONTAINER_NAME) cat /var/lib/ryd/pki/admin.kubeconfig \
		| sed 's#https://[^:]*:6443#https://127.0.0.1:6443#g' > $(KUBECONFIG_OUT)

conformance:
	RYD_IMAGE=$(IMAGE) cargo test --locked -p ryd-conformance --test suite client_gaps::client_gaps -- --ignored --nocapture

clean:
	cargo clean
	rm -rf dist

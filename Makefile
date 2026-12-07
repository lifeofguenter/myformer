SHELL := bash

bold := $(shell tput bold 2>/dev/null)
sgr0 := $(shell tput sgr0 2>/dev/null)

APP_GIT_URL		:= $(shell git -C '$(CURDIR)' remote get-url origin 2>/dev/null)
ifdef GITHUB_REPOSITORY
	REPO_ORG		:= $(shell echo '$(GITHUB_REPOSITORY)' | cut -d/ -f1)
	REPO_NAME		:= $(shell echo '$(GITHUB_REPOSITORY)' | cut -d/ -f2)
else
	REPO_ORG		:= $(shell [[ '$(APP_GIT_URL)' =~ ([^/:]+)/([^/]+)\.git$$ ]] && echo "$${BASH_REMATCH[1]}")
	REPO_NAME		:= $(shell [[ '$(APP_GIT_URL)' =~ ([^/:]+)/([^/]+)\.git$$ ]] && echo "$${BASH_REMATCH[2]}")
endif
ifdef GITHUB_SHA
	GIT_COMMIT		:= $(GITHUB_SHA)
else
	GIT_COMMIT		?= $(shell git -C '$(CURDIR)' log -1 --pretty=%H 2>/dev/null)
endif

REPO_ORG	:= $(shell echo '$(REPO_ORG)' | tr '[:upper:]' '[:lower:]')
REPO_NAME	:= $(shell echo '$(REPO_NAME)' | tr '[:upper:]' '[:lower:]')

DOCKER_REPO ?= ghcr.io/$(REPO_ORG)/$(REPO_NAME)

# The release a build is (1.2.3), which the binary reports and the image is
# tagged with: CI sets it from the tag it builds. Empty, the binary says dev
# and the image is tagged with the commit.
VERSION ?=
ifdef VERSION
	DOCKER_TAG	?= $(VERSION)
else
	DOCKER_TAG	?= dev-$(GIT_COMMIT)
endif

# The architecture this machine builds the image for, as the image tags and
# the release binaries name it.
ARCH ?= $(shell uname -m | sed -e 's/^x86_64$$/amd64/' -e 's/^aarch64$$/arm64/')
ARCHES := amd64 arm64


.PHONY: all
all:


# ---------------------------------------------------------------------------
# The binary.

.PHONY: build fmt lint
build:
	cargo build --all-targets --locked

fmt:
	cargo fmt --check

lint:
	cargo clippy --all-targets --all-features -- -D warnings


# The tests' MySQL on this machine. In CI it is the test job's service
# instead, so nothing is started there.
TEST_COMPOSE := docker compose -f docker-compose.test.yml

.PHONY: test-up
test-up:
ifndef CI
	$(TEST_COMPOSE) up -d --wait --wait-timeout 180
endif


.PHONY: test-down
test-down:
	$(TEST_COMPOSE) down -v


# A test whose MySQL is not running skips, naming the command that starts it.
# Quiet: a passing test is a dot, a failing one its failure.
.PHONY: test
test: test-up
	cargo test --locked -q


# A transformed dump loaded with util.loadDump must come out as `myformer
# import` of the original (tests/e2e.sh). mysqlsh runs in the test MySQL's
# container: CI names its service's.
MYFORMER_E2E_CONTAINER ?= $(shell $(TEST_COMPOSE) ps -q mysql 2>/dev/null)

.PHONY: e2e
e2e: test-up
	cargo build --locked -q --bin myformer
	MYFORMER_E2E_CONTAINER='$(MYFORMER_E2E_CONTAINER)' tests/e2e.sh target/debug/myformer


# Rebuilds tests/fixtures/dump from tests/fixtures/schema.sql with mysqlsh.
.PHONY: fixture
fixture:
	tests/fixtures/make-dump.sh


# Rebuilds tests/fixtures/tls: the test MySQL's CA and certificate, and a
# client certificate.
.PHONY: certs
certs:
	tests/fixtures/tls/make-certs.sh


# ---------------------------------------------------------------------------
# Coverage.
#
# MYFORMER_TEST_STRICT=1 turns a skipped test into a failure: a number that
# skipped the MySQL tests would report only what needed no server.
#
# The tests run under cargo-nextest (.config/nextest.toml), which writes the
# JUnit file test-summary reads. coverage.json is for the summary and the
# floor, lcov.info for Coveralls.
#
# The pipeline runs coverage-run, test-summary, coverage-report and
# coverage-gate as separate steps, so a failing test still leaves its summary
# behind; `coverage` is the same for a laptop, with cargo-llvm-cov and
# cargo-nextest installed.

.PHONY: coverage coverage-run coverage-report coverage-gate test-summary

coverage: test-up coverage-run coverage-report coverage-gate

COVERAGE_IGNORE := --ignore-filename-regex '(^|/)tests/'

# CI's cache restores target/: the last run's results must not stand in for
# a run that did not get as far.
coverage-run:
	rm -f coverage.json lcov.info target/nextest/ci/junit.xml
	MYFORMER_TEST_STRICT=1 NEXTEST_PROFILE=ci cargo llvm-cov nextest --locked --no-report --cargo-quiet
	cargo llvm-cov report $(COVERAGE_IGNORE) --json --output-path coverage.json
	cargo llvm-cov report $(COVERAGE_IGNORE) --lcov --output-path lcov.info

# The last coverage run's tests, as Markdown: a line per test binary and
# every failure.
test-summary:
	@python3 scripts/test-summary.py target/nextest/ci/junit.xml

# The log gets a per-directory table, the step summary the shared one
# (scripts/coverage-summary.mjs). Where GITHUB_STEP_SUMMARY is unset this
# only prints.
coverage-report:
	@test -f coverage.json || { echo "_No coverage data: the test run did not finish._" \
		| tee -a "$${GITHUB_STEP_SUMMARY:-/dev/null}"; exit 0; }
	@node tools/coverage-gate.mjs coverage.json 0
	@node scripts/coverage-summary.mjs coverage.json >> "$${GITHUB_STEP_SUMMARY:-/dev/null}"

# Just under what the suite reaches: the rest are error arms only a failing
# disk or a server dropping the connection can reach.
coverage-gate:
	@node tools/coverage-gate.mjs coverage.json 90 >/dev/null


# ---------------------------------------------------------------------------
# The image, and the binary copied out of it.

.PHONY: docker-build
docker-build:
	$(info )
	$(info 👷🔨 $(bold)Building $(DOCKER_REPO):$(DOCKER_TAG)$(sgr0) 👷🔨)
	$(info )
	docker build \
		--pull \
		--build-arg MYFORMER_VERSION='$(VERSION)' \
		-t '$(DOCKER_REPO):$(DOCKER_TAG)' \
		.


# This architecture's image, as <tag>-<arch>. Each architecture is built
# and pushed on a machine of its own; `manifest` joins them.
.PHONY: publish
publish:
	$(info )
	$(info 🐳🚀 $(bold)Publishing: $(DOCKER_REPO):$(DOCKER_TAG)-$(ARCH)$(sgr0) 🐳🚀)
	$(info )
	docker tag '$(DOCKER_REPO):$(DOCKER_TAG)' '$(DOCKER_REPO):$(DOCKER_TAG)-$(ARCH)'
	docker push '$(DOCKER_REPO):$(DOCKER_TAG)-$(ARCH)'


# Every architecture's image under one name, which a pull resolves to the
# puller's: the tag, and for a release also its major version and latest.
.PHONY: manifest
manifest:
	$(info )
	$(info 🐳🚀 $(bold)Publishing: $(DOCKER_REPO):$(DOCKER_TAG) ($(ARCHES))$(sgr0) 🐳🚀)
	$(info )
	docker buildx imagetools create \
		-t '$(DOCKER_REPO):$(DOCKER_TAG)' \
		$(if $(VERSION),-t '$(DOCKER_REPO):$(firstword $(subst ., ,$(VERSION)))' -t '$(DOCKER_REPO):latest') \
		$(foreach arch,$(ARCHES),'$(DOCKER_REPO):$(DOCKER_TAG)-$(arch)')


# The Linux binary a release carries for this architecture, out of the
# image just built.
.PHONY: binary
binary:
	mkdir -p bin
	id="$$(docker create '$(DOCKER_REPO):$(DOCKER_TAG)')" \
		&& docker cp "$$id:/myformer" bin/myformer-linux-$(ARCH); \
		rc=$$?; docker rm "$$id" > /dev/null; exit $$rc

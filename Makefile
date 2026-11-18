# iot-power-tui build entry points.
#
#   make build            terminal binary iot-power-tui (default)
#   make build GUI=1      GPUI binary iot-power-gui (same as: make gui)
#   make gui              build the GPUI binary
#   make run-gui          run the GPUI binary with --mock data
#   make gui RELEASE=1    optimized (release) GPUI build
#
# GNU make is required (Unix, or Git Bash on Windows). On Windows without
# make, use make.bat with the same targets and the same GUI=1 / RELEASE=1 switches.

GUI ?= 0
RELEASE ?= 0
CARGO ?= cargo

ifeq ($(GUI),1)
  FEATURES := --features gui
  BIN := --bin iot-power-gui
else
  FEATURES :=
  BIN :=
endif

ifeq ($(RELEASE),1)
  PROFILE := --release
else
  PROFILE :=
endif

.PHONY: all build gui build-all run run-gui check test lint fmt fmt-check clean help

all: build

build: ## Build the default terminal binary; GUI=1 builds the GPUI binary instead
	$(CARGO) build $(PROFILE) $(FEATURES) $(BIN)

gui: ## Build the GPUI binary iot-power-gui (requires the gui feature)
	$(CARGO) build $(PROFILE) --features gui --bin iot-power-gui

build-all: ## Build both the terminal and the GPUI binaries
	$(CARGO) build $(PROFILE)
	$(CARGO) build $(PROFILE) --features gui --bin iot-power-gui

run: ## Run the terminal frontend against generated measurements
	$(CARGO) run $(PROFILE) -- --mock

run-gui: ## Run the GPUI frontend against generated measurements
	$(CARGO) run $(PROFILE) --features gui --bin iot-power-gui -- --mock

check: ## Type-check both feature sets
	$(CARGO) check
	$(CARGO) check --features gui

test: ## Run the test suite for both feature sets
	$(CARGO) test
	$(CARGO) test --features gui

lint: ## Run clippy for both feature sets
	$(CARGO) clippy --all-targets -- -D warnings
	$(CARGO) clippy --all-targets --features gui -- -D warnings

fmt: ## Format the sources
	$(CARGO) fmt

fmt-check: ## Verify formatting without changing files
	$(CARGO) fmt -- --check

clean: ## Remove build artifacts
	$(CARGO) clean

help: ## List the available targets and variables
	@echo "targets: build gui build-all run run-gui check test lint fmt fmt-check clean help"
	@echo "variables: GUI=1 (build the GPUI binary), RELEASE=1 (optimized build), CARGO=<cargo executable>"

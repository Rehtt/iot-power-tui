@echo off
rem Windows launcher with the same targets as the Makefile.
rem   make.bat build                 terminal binary
rem   make.bat build GUI=1           GPUI binary (cmd splits this into GUI 1)
rem   make.bat build GUI=1 RELEASE=1 GPUI release binary
rem   set GUI=1 ^&^& make.bat build   GPUI binary via environment
rem   make.bat gui | run-gui | check | test | lint | fmt | clean | help
setlocal
set "REQ_GUI=%GUI%"
set "REQ_RELEASE=%RELEASE%"
set "GUI=0"
set "RELEASE=0"
if /I "%REQ_GUI%"=="1" set "GUI=1"
if /I "%REQ_RELEASE%"=="1" set "RELEASE=1"
set "TARGET="
:parse
if "%~1"=="" goto dispatch
if "%~1"=="GUI=1" (
  set "GUI=1"
  shift
  goto parse
)
if "%~1"=="GUI" (
  set "GUI=1"
  shift
  shift
  goto parse
)
if "%~1"=="RELEASE=1" (
  set "RELEASE=1"
  shift
  goto parse
)
if "%~1"=="RELEASE" (
  set "RELEASE=1"
  shift
  shift
  goto parse
)
set "TARGET=%~1"
shift
goto parse
:dispatch
set "FEATURES="
set "BIN="
set "PROFILE="
if "%GUI%"=="1" (
  set "FEATURES=--features gui"
  set "BIN=--bin iot-power-gui"
)
if "%RELEASE%"=="1" set "PROFILE=--release"
if /I "%TARGET%"=="build" goto build
if /I "%TARGET%"=="gui" goto gui
if /I "%TARGET%"=="build-all" goto buildall
if /I "%TARGET%"=="run" goto run
if /I "%TARGET%"=="run-gui" goto rungui
if /I "%TARGET%"=="check" goto check
if /I "%TARGET%"=="test" goto test
if /I "%TARGET%"=="lint" goto lint
if /I "%TARGET%"=="fmt" goto fmt
if /I "%TARGET%"=="fmt-check" goto fmtcheck
if /I "%TARGET%"=="clean" goto clean
goto help

:build
cargo build %PROFILE% %FEATURES% %BIN%
exit /b %ERRORLEVEL%
:gui
cargo build %PROFILE% --features gui --bin iot-power-gui
exit /b %ERRORLEVEL%
:buildall
cargo build %PROFILE% && cargo build %PROFILE% --features gui --bin iot-power-gui
exit /b %ERRORLEVEL%
:run
cargo run -- --mock
exit /b %ERRORLEVEL%
:rungui
cargo run %PROFILE% --features gui --bin iot-power-gui -- --mock
exit /b %ERRORLEVEL%
:check
cargo check && cargo check --features gui
exit /b %ERRORLEVEL%
:test
cargo test && cargo test --features gui
exit /b %ERRORLEVEL%
:lint
cargo clippy --all-targets -- -D warnings && cargo clippy --all-targets --features gui -- -D warnings
exit /b %ERRORLEVEL%
:fmt
cargo fmt
exit /b %ERRORLEVEL%
:fmtcheck
cargo fmt -- --check
exit /b %ERRORLEVEL%
:clean
cargo clean
exit /b %ERRORLEVEL%
:help
echo targets: build gui build-all run run-gui check test lint fmt fmt-check clean help
echo variables: GUI=1 (build the GPUI binary), RELEASE=1 (optimized build)
exit /b 0

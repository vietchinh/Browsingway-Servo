#!/usr/bin/env bash
# Release build of the renderer with profile-guided optimization (PGO), then the plugin.
#
#   1. build an instrumented renderer (-Cprofile-generate)
#   2. run the training workload (testing/tests/e2e.rs `pgo_training`: a DPS meter fed by a fake ACT,
#      with mouse hovering) — the renderer writes a profile when it exits
#   3. merge the profile (llvm-profdata from `rustup component add llvm-tools`)
#   4. build the optimized renderer (-Cprofile-use) and package the plugin with it
#
# Everything goes to target/pgo. Regular builds are unaffected; rerun this for each release
# (a stale profile is never wrong, only less effective).
#
#   tools/build-pgo.sh
#   PGO_RUNNER="<command that runs Windows programs>" tools/build-pgo.sh   # on a non-Windows host
set -euo pipefail

cd "$(dirname "$0")/.."
# Git Bash on Windows: C:/... paths, which both bash and the native tools understand.
native() { cygpath -m "$1" 2>/dev/null || echo "$1"; }
root=$(native "$PWD")
pgo=$root/target/pgo
release=x86_64-pc-windows-msvc/release
read -ra runner <<< "${PGO_RUNNER:-}"

profdata=$(find "$(native "$(rustc --print sysroot)")/lib/rustlib" -path '*/bin/llvm-profdata*' -type f | head -1)
[ -n "$profdata" ] || { echo "llvm-profdata not found: rustup component add llvm-tools" >&2; exit 1; }

echo "== 1/4 instrumented renderer"
CARGO_TARGET_DIR=$pgo/gen RUSTFLAGS="-Cprofile-generate" cargo build --release

echo "== 2/4 training"
test_exe=$(CARGO_TARGET_DIR=$pgo/test cargo test --release -p bw-testing --test e2e --no-run --message-format=json \
	| grep -o '"executable":"[^"]*e2e-[^"]*"' | cut -d'"' -f4 | sed 's|\\\\|/|g' | tail -1)
stage=$pgo/train
rm -rf "$stage" && mkdir -p "$stage"
cp "$pgo/gen/$release/browsingway-renderer.exe" "$test_exe" "$stage/"
cp "$pgo"/gen/$release/build/mozangle-*/out/{libEGL,libGLESv2}.dll "$stage/"
[ -f redist/d3dcompiler_47.dll ] && cp redist/d3dcompiler_47.dll "$stage/"
# The test finds the renderer next to itself; the renderer writes its profile into the
# working directory.
(cd "$stage" && BW_RENDERER_EXE=browsingway-renderer.exe LLVM_PROFILE_FILE="pgo-%p-%m.profraw" \
	"${runner[@]}" "$stage/$(basename "$test_exe")" pgo_training --ignored --nocapture) || true
ls "$stage"/*.profraw >/dev/null 2>&1 || { echo "no profile written: did the training run? (PGO_RUNNER on non-Windows hosts)" >&2; exit 1; }

echo "== 3/4 merge"
"$profdata" merge -o "$pgo/merged.profdata" "$stage"/*.profraw

echo "== 4/4 optimized renderer and plugin"
CARGO_TARGET_DIR=$pgo/use RUSTFLAGS="-Cprofile-use=$pgo/merged.profdata" cargo build --release
dotnet build ../Browsingway.sln -c Release -p:BrowsingwayRendererDir="$pgo/use/$release/"
echo "PGO build done: plugin in ../out (renderer from $pgo/use/$release)"

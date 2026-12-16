#!/usr/bin/env bash
# Build everything steamac needs, in dependency order. Each step is idempotent and can be
# re-run on its own (see manual/building.md). Needs: macOS 15+ on Apple silicon, Xcode, Homebrew,
# rustup, OrbStack (or another Docker with arm64 + privileged containers).
#
#   ./build.sh            host stack, guest kernel, guest Venus Mesa, disk image
#   ./build.sh host       only the macOS side (MoltenVK, KosmicKrisp on macOS 26+, libepoxy,
#                         virglrenderer, libkrun, shader store, launcher)
#   ./build.sh guest      only the guest side (kernel, rootfs, Mesa, initramfs, layer, disk)
#   ./build.sh guest-artifacts  guest artifacts for packaging, without building a SteamOS disk
#   ./build.sh dxmt       DXMT host executor + guest dlls/unixlib (requires Rosetta and linux/amd64 Docker)
#   ./build.sh d3dmetal   just the GPTK pieces below (implies STEAMAC_GPTK=1)
#
# GPTK (Apple D3DMetal through Neptune) is not built or shipped by default: with it on, the
# guest's D3D12 descriptor handles reach D3DMetal as host pointers in an unsandboxed Intel worker.
# STEAMAC_GPTK=1 opts in for all/host/guest/guest-artifacts: the Neptune virglrenderer and its
# Intel virgl_render_server worker, the libd3dmetal-native adapter, the guest Neptune payload
# (guest/neptune, needs Docker) in the layer, and both host pieces in the app (bundle.sh reads
# the same variable). Without it, a build removes those pieces left in work/out by an earlier
# opt-in build, so the next app and layer do not carry them.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

gptk() { [[ ${STEAMAC_GPTK:-} == 1 ]]; }

renderer() {
    if gptk; then
        host/virglrenderer/build.sh --neptune
        host/virglrenderer/build-neptune-d3dmetal.sh
    else
        # The Venus-only build also removes an earlier opt-in build's Intel worker.
        host/virglrenderer/build.sh
        rm -f work/out/host/lib/libd3dmetal-native.dylib
    fi
}

neptune_payload() {
    if gptk; then
        guest/neptune/build.sh
    elif [[ -e work/out/neptune-payload || -e work/out/neptune.inputs.json ]]; then
        echo ">> GPTK off (STEAMAC_GPTK unset): removing work/out/neptune-payload from an earlier opt-in build" >&2
        rm -rf work/out/neptune-payload work/out/neptune.inputs.json
    fi
}

host() {
    host/moltenvk/build.sh
    # KosmicKrisp needs Metal 4 (macOS 26+); without it the app offers MoltenVK only.
    if (($(sw_vers -productVersion | cut -d. -f1) >= 26)); then
        host/kosmickrisp/build.sh
    else
        echo "KosmicKrisp skipped: needs macOS 26 or newer" >&2
    fi
    host/libepoxy/build.sh
    renderer
    host/libkrun/build.sh
    host/shader-store/build.sh
    host/launcher/build.sh
}

guest_artifacts() {
    guest/kernel/build.sh
    scripts/build-image.sh builder rootfs
    # An explicit image override still goes through Mesa's verifier.
    if [[ -z ${ROOTFS_IMG:-} ]] && python3 scripts/guest-artifacts.py check mesa >/dev/null 2>&1; then
        echo ">> guest Mesa: reused verified libraries"
    else
        guest/mesa/build.sh
    fi
    neptune_payload
    scripts/build-image.sh initramfs layer
}

guest() {
    guest_artifacts
    scripts/build-image.sh disk check
}

case ${1:-all} in
    host) host ;;
    guest) guest ;;
    guest-artifacts) guest_artifacts ;;
    dxmt) host/dxmt/build.sh ;;
    d3dmetal)
        export STEAMAC_GPTK=1
        neptune_payload
        renderer
        ;;
    all) guest; host ;;  # Launcher packaging requires current guest artifacts.
    *) echo "usage: $0 [all|host|guest|guest-artifacts|dxmt|d3dmetal]" >&2; exit 64 ;;
esac

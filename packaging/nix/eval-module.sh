#!/usr/bin/env bash
# eval-module.sh — evaluate the NixOS system module against the locked nixpkgs
#
# 词法与 Bash 夹具不能证明 flake 能求值：本脚本用锁定的 flake.lock 对真实
# nixpkgs 做 nixosSystem 求值，并读回生成的 activation script 顺序原件。
# 需要 nix（flake 命令）与网络/已缓存 nixpkgs；无 nix 时明确退出非零，不用
# 夹具冒充。
#
# 用法：bash packaging/nix/eval-module.sh [flake-ref]
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
FLAKE_REF="${1:-git+file://$REPO_ROOT?dir=packaging/nix}"

if ! command -v nix >/dev/null 2>&1; then
    echo "eval-module.sh: nix is not installed; cannot prove module evaluation" >&2
    echo "eval-module.sh: install nix (e.g. https://nixos.org/download) or run this in CI where it is installed" >&2
    exit 2
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

cat > "$WORK/eval.nix" <<'NIX'
{ flakeRef }:
let
  flake = builtins.getFlake flakeRef;
  nixpkgs = flake.inputs.nixpkgs;
  eval = nixpkgs.lib.nixosSystem {
    system = "x86_64-linux";
    modules = [ flake.nixosModules.default ];
  };
  cfg = eval.config;
  pkg = flake.packages.x86_64-linux.agent-shell;
  script = cfg.system.activationScripts.script;
  hasDrv = list: builtins.any (p: (p.drvPath or "") == pkg.drvPath) list;
in {
  nixpkgsRev = nixpkgs.rev or "unknown";
  nixpkgsShortRev = nixpkgs.shortRev or "unknown";
  pkgVersion = pkg.version;
  activationDeps = cfg.system.activationScripts.agent-shell-uinput.deps;
  activationNames = builtins.attrNames cfg.system.activationScripts;
  script = script;
  udevHasPkg = hasDrv cfg.services.udev.packages;
  systemPackagesHasPkg = hasDrv cfg.environment.systemPackages;
  systemdPackagesHasPkg = hasDrv cfg.systemd.packages;
  bootKernelModules = cfg.boot.kernelModules;
  daemonWantedBy = cfg.systemd.user.services.agent-shell-daemon.wantedBy;
}
NIX

NIX_BIN="$(command -v nix)"
"$NIX_BIN" --extra-experimental-features 'nix-command flakes' eval --impure --json \
    --apply "f: f { flakeRef = \"$FLAKE_REF\"; }" -f "$WORK/eval.nix" \
    > "$WORK/eval.json" 2> "$WORK/eval.err" || {
    echo "eval-module.sh: nixosSystem evaluation failed" >&2
    cat "$WORK/eval.err" >&2
    exit 1
}

python3 - "$WORK/eval.json" <<'PY'
import json
import sys

with open(sys.argv[1]) as fh:
    data = json.load(fh)

deps = data["activationDeps"]
names = data["activationNames"]
script = data["script"]

print(f"nixpkgs.rev={data['nixpkgsRev']} short={data['nixpkgsShortRev']}")
print(f"pkg.version={data['pkgVersion']}")
print(f"activation.agent-shell-uinput.deps={','.join(deps)}")
print(f"activationScripts={','.join(names)}")
print(f"udevHasPkg={data['udevHasPkg']} systemPackagesHasPkg={data['systemPackagesHasPkg']} systemdPackagesHasPkg={data['systemdPackagesHasPkg']}")
print(f"bootKernelModules={','.join(data['bootKernelModules'])}")
print(f"daemonWantedBy={','.join(data['daemonWantedBy'])}")

# 打印生成脚本里实际排序的片段头（原样），供人工核对顺序
lines = script.splitlines()
for idx, line in enumerate(lines, 1):
    if "Activation script snippet" in line or "agent-shell-uinput" in line:
        print(f"script:{idx}:{line}")

errors = []
if "udevd" not in deps or "etc" not in deps:
    errors.append(f"agent-shell-uinput deps must include udevd and etc, got {deps}")
if "udevd" not in names or "etc" not in names:
    errors.append(f"activationScripts must define udevd and etc, got {names}")
if not data["udevHasPkg"]:
    errors.append("services.udev.packages must include the agent-shell package")
if not data["systemPackagesHasPkg"]:
    errors.append("environment.systemPackages must include the agent-shell package")
if not data["systemdPackagesHasPkg"]:
    errors.append("systemd.packages must include the agent-shell package")
if "uinput" not in data["bootKernelModules"]:
    errors.append("boot.kernelModules must include uinput")
if "graphical-session.target" not in data["daemonWantedBy"]:
    errors.append("agent-shell-daemon must be wanted by graphical-session.target")

udevd_idx = next((i for i, l in enumerate(lines) if "Activation script snippet udevd" in l), None)
etc_idx = next((i for i, l in enumerate(lines) if "Activation script snippet etc" in l), None)
our_idx = next((i for i, l in enumerate(lines) if "Activation script snippet agent-shell-uinput" in l), None)
if udevd_idx is None:
    errors.append("generated activation script has no udevd snippet")
if etc_idx is None:
    errors.append("generated activation script has no etc snippet")
if our_idx is None:
    errors.append("generated activation script has no agent-shell-uinput snippet")
if udevd_idx is not None and our_idx is not None and not (udevd_idx < our_idx):
    errors.append("generated activation script runs agent-shell-uinput before udevd")
if etc_idx is not None and our_idx is not None and not (etc_idx < our_idx):
    errors.append("generated activation script runs agent-shell-uinput before etc")
if "|| exit 1" not in script:
    errors.append("generated activation script does not propagate activation failure")

if errors:
    for err in errors:
        print(f"eval-module.sh: FAIL: {err}", file=sys.stderr)
    sys.exit(1)
print("eval-module.sh: PASS")
PY

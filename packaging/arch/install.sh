#!/bin/sh
# install.sh — Arch supported install/upgrade entry (C-163)
#
# Separates non-root package building from root installation and verification:
#   1. Builds into a fresh temporary PKGDEST with `makepkg -f` so switching
#      revisions never reuses a stale same-name archive. When invoked as root
#      (directly or via sudo), drops privileges to a non-root build user before
#      calling makepkg (makepkg refuses EUID=0), giving that build user a
#      private writable HOME, CARGO_HOME, XDG_CACHE_HOME and RUSTUP_HOME inside
#      the temporary workspace (never /root or a read-only system account HOME).
#      Build prerequisites (base-devel, git, PKGBUILD makedepends) are expected
#      from the system; missing dependencies fail at build stage with the
#      missing tool/package reported, without elevating the build user.
#   2. Optionally preserves the built archive(s) into AGENT_SHELL_ARCHIVE_OUT
#      for candidate verification, installs them with `pacman -U --noconfirm`
#      as root, and prints their sha256sum and source commit.
#   3. Runs the same post_install apply/verify routine as root and propagates
#      its exit status (libalpm ignores scriptlet return codes).
# Re-running after fixing the cause is idempotent.
set -eu

case "$0" in
    */*) SCRIPT_DIR=${0%/*} ;;
    *) SCRIPT_DIR=. ;;
esac
SCRIPT_DIR=$(cd "$SCRIPT_DIR" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)

# Resolve `id` via external /usr/bin/env so shells with a built-in `id` do not
# bypass PATH resolution.
ext_id() {
    /usr/bin/env id "$@"
}

SOURCE_COMMIT=${AGENT_SHELL_SOURCE_COMMIT:-$(git -C "$REPO_ROOT" -c safe.directory="$REPO_ROOT" rev-parse HEAD 2>/dev/null || true)}
if [ -z "$SOURCE_COMMIT" ]; then
    echo "install.sh: cannot determine source commit from $REPO_ROOT (pass AGENT_SHELL_SOURCE_COMMIT or run from a git checkout)" >&2
    exit 1
fi

run_as_root() {
    if [ "$(ext_id -u)" -eq 0 ]; then
        "$@"
    else
        sudo "$@"
    fi
}

check_build_prereqs() {
    missing=
    for tool in git cargo pkg-config makepkg; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            missing="${missing:+$missing, }$tool"
        fi
    done
    if [ -n "$missing" ]; then
        echo "install.sh: build stage failed: missing required build tools: $missing (install base-devel, git, rust/cargo, pkgconf, systemd, polkit)" >&2
        exit 1
    fi
}

check_build_prereqs

BUILD_WORK=$(mktemp -d)
trap 'rm -rf "$BUILD_WORK"' EXIT
mkdir -p "$BUILD_WORK/pkgsrc" "$BUILD_WORK/pkgdest" "$BUILD_WORK/builddir" \
         "$BUILD_WORK/srcdest" "$BUILD_WORK/logdest" \
         "$BUILD_WORK/home" "$BUILD_WORK/cargo-home" \
         "$BUILD_WORK/xdg-cache" "$BUILD_WORK/rustup-home"
cp "$SCRIPT_DIR/PKGBUILD" "$SCRIPT_DIR/agent-shell.install" "$BUILD_WORK/pkgsrc/"

if [ "$(ext_id -u)" -eq 0 ]; then
    BUILD_USER=${AGENT_SHELL_BUILD_USER:-${SUDO_USER:-}}
    if [ -z "$BUILD_USER" ] || [ "$BUILD_USER" = "root" ] || [ "$(ext_id -u "$BUILD_USER" 2>/dev/null || echo 0)" -eq 0 ]; then
        BUILD_USER=nobody
    fi
    BUILD_UID=$(ext_id -u "$BUILD_USER" 2>/dev/null || echo 0)
    if [ "$BUILD_UID" -eq 0 ]; then
        echo "install.sh: no non-root build user available for makepkg (set AGENT_SHELL_BUILD_USER)" >&2
        exit 1
    fi
    chmod 755 "$BUILD_WORK"
    chown -R "$BUILD_USER" "$BUILD_WORK"
    (cd "$BUILD_WORK/pkgsrc" && runuser -u "$BUILD_USER" -- \
        /usr/bin/env \
            HOME="$BUILD_WORK/home" \
            CARGO_HOME="$BUILD_WORK/cargo-home" \
            XDG_CACHE_HOME="$BUILD_WORK/xdg-cache" \
            RUSTUP_HOME="$BUILD_WORK/rustup-home" \
            PKGDEST="$BUILD_WORK/pkgdest" \
            BUILDDIR="$BUILD_WORK/builddir" \
            SRCDEST="$BUILD_WORK/srcdest" \
            LOGDEST="$BUILD_WORK/logdest" \
            AGENT_SHELL_SOURCE_COMMIT="$SOURCE_COMMIT" \
            makepkg -f --noconfirm) || {
        rc=$?
        echo "install.sh: build stage failed (makepkg exited $rc as $BUILD_USER); verify base-devel, git and PKGBUILD makedepends are installed" >&2
        exit "$rc"
    }
else
    (cd "$BUILD_WORK/pkgsrc" && \
        /usr/bin/env \
            HOME="$BUILD_WORK/home" \
            CARGO_HOME="$BUILD_WORK/cargo-home" \
            XDG_CACHE_HOME="$BUILD_WORK/xdg-cache" \
            RUSTUP_HOME="$BUILD_WORK/rustup-home" \
            PKGDEST="$BUILD_WORK/pkgdest" \
            BUILDDIR="$BUILD_WORK/builddir" \
            SRCDEST="$BUILD_WORK/srcdest" \
            LOGDEST="$BUILD_WORK/logdest" \
            AGENT_SHELL_SOURCE_COMMIT="$SOURCE_COMMIT" \
            makepkg -f --noconfirm) || {
        rc=$?
        echo "install.sh: build stage failed (makepkg exited $rc); verify base-devel, git and PKGBUILD makedepends are installed" >&2
        exit "$rc"
    }
fi

set --
for pkg in "$BUILD_WORK"/pkgdest/agent-shell-*.pkg.tar.*; do
    case "$pkg" in
        *.sig|*"*"*) continue ;;
    esac
    [ -f "$pkg" ] && set -- "$@" "$pkg"
done
if [ "$#" -eq 0 ]; then
    echo "install.sh: makepkg produced no agent-shell package archive in $BUILD_WORK/pkgdest" >&2
    exit 1
fi

if [ -n "${AGENT_SHELL_ARCHIVE_OUT:-}" ]; then
    mkdir -p "$AGENT_SHELL_ARCHIVE_OUT"
    cp "$@" "$AGENT_SHELL_ARCHIVE_OUT/"
fi

echo "agent-shell: arch source_commit=$SOURCE_COMMIT" >&2
sha256sum "$@" >&2
run_as_root pacman -U --noconfirm "$@" || exit $?
run_as_root sh -c '. "$1"; post_install' sh "$SCRIPT_DIR/agent-shell.install" || exit $?

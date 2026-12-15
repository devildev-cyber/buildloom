#!/bin/sh
# Builds a self-contained source archive of BuildLoom: the files tracked by
# git (or not ignored by it), plus every Cargo dependency vendored under
# vendor/ with a .cargo/config.toml that uses them. The archive builds
# without network access. Build output (target/), git metadata and
# BuildLoom's own state (.buildloom/, examples/*/build/) are left out.
#
#     scripts/package-source.sh [ARCHIVE]
#         ARCHIVE defaults to ../buildloom-VERSION-src.tar.gz; a name
#         ending in .zip makes a zip file instead.
#
#     scripts/package-source.sh --verify ARCHIVE
#         Extracts ARCHIVE into a temporary directory and builds and tests
#         it with an empty CARGO_HOME and --offline, so nothing can come
#         from the network or from this machine's Cargo cache.
#
# Packaging needs git, cargo and network access for `cargo vendor`, unless
# every dependency is already in the local Cargo cache.
set -eu

die() {
    printf 'package-source: %s\n' "$*" >&2
    exit 1
}

absolute() {
    case $1 in
        /*) printf '%s\n' "$1" ;;
        *) printf '%s/%s\n' "$PWD" "$1" ;;
    esac
}

verify() {
    archive=$(absolute "$1")
    [ -f "$archive" ] || die "$archive: no such file"
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    case $archive in
        *.zip) (cd "$work" && unzip -q "$archive") ;;
        *) tar -C "$work" -xzf "$archive" ;;
    esac
    set -- "$work"/buildloom-*
    [ -d "$1" ] || die "$archive: no buildloom-* directory inside"
    for unwanted in target .git .buildloom examples/calc/build; do
        [ ! -e "$1/$unwanted" ] || die "$archive contains $unwanted"
    done
    mkdir "$work/cargo-home"
    printf 'verifying %s with an empty CARGO_HOME, offline\n' "$archive"
    (
        cd "$1"
        export CARGO_HOME="$work/cargo-home"
        export CARGO_TARGET_DIR="$work/target"
        cargo build --locked --offline --release
        cargo test --locked --offline --all-targets
    )
    printf 'verified: %s\n' "$archive"
}

package() {
    root=$(git rev-parse --show-toplevel) || die "not in a git checkout"
    version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
    [ -n "$version" ] || die "no version in Cargo.toml"
    name="buildloom-$version"
    archive=$(absolute "${1:-$root/../$name-src.tar.gz}")
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT
    mkdir "$stage/$name"

    (
        cd "$root"
        git ls-files -z --cached --others --exclude-standard |
            grep -zvE '^(target/|\.git/|vendor/|\.cargo/)|(^|/)\.buildloom/|^examples/[^/]+/build/' |
            tar --null -T - -cf - |
            tar -C "$stage/$name" -xf -
    )

    printf 'vendoring dependencies\n'
    (cd "$stage/$name" && cargo vendor --locked --versioned-dirs vendor >/dev/null)
    mkdir -p "$stage/$name/.cargo"
    cat >"$stage/$name/.cargo/config.toml" <<'EOF'
# Written by scripts/package-source.sh: build from the vendored sources.
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

    # Reproducible metadata: sorted names, fixed owner, the commit's time.
    epoch=${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct)}
    rm -f "$archive"
    case $archive in
        *.zip)
            find "$stage/$name" -exec touch -h -d "@$epoch" {} +
            (cd "$stage" && find "$name" -print | LC_ALL=C sort | zip -qX -@ "$archive")
            ;;
        *)
            tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner \
                --mtime="@$epoch" -czf "$archive" "$name"
            ;;
    esac
    printf 'wrote %s (%s)\n' "$archive" "$(du -h "$archive" | cut -f1)"
}

case ${1:-} in
    --verify)
        [ $# -eq 2 ] || die "usage: package-source.sh --verify ARCHIVE"
        verify "$2"
        ;;
    -h | --help)
        sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
        ;;
    *)
        [ $# -le 1 ] || die "usage: package-source.sh [ARCHIVE]"
        package "$@"
        ;;
esac

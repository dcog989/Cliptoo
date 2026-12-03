# --- just conventions ---------------------------------------------------------------
# - One runner per repo: no Makefile; scripts stay in package.json/Cargo.toml; CI calls `just`, never the tool underneath.
# - Same recipe names everywhere; add a recipe instead of typing the raw tool.
# - Stages exist where the project has them; a missing stage is exempt, lint and format never.
# - `install` is the only `sudo` recipe. Optional: dev, run, package, clean, update, release.
# - check mirrors CI, lockfiles included (`cargo test --locked`, `bun install --frozen-lockfile`); jobs may narrow it to `just lint` / `just test`.
# - Forwarding recipes are one body line, never the script body; cross-directory work lives here, not in a `package.json` script that `cd`s away.
# - Recipes hold only unguessable knowledge: flags, ordering, env vars, install prefixes, tool versions; not a `cargo build` alias.
# - POSIX `sh` unless fish is needed; no secrets, no network in `check`, no system mutation outside `install`.
# - No recipe installs or downloads tools: call them from PATH; CI pins and installs them.
# - CI jobs that lack a tool narrow `check`, never add an install step to a recipe.
# - Hooks pass file lists to `*-staged` and argument recipes.
# - Edit this header in `~/Projects/.scaffold/template/justfile.jinja` first, then the repos.
# --- end just conventions -----------------------------------------------------------

import? 'format.just'

#----------------------------------------------------------------------
# Verify the repo: lint, format check, tests, build and workflows.
default: check

#----------------------------------------------------------------------
# Biome over a file list, as the pre-commit hook passes it.
biome-staged *files:
    biome check --no-errors-on-unmatched --files-ignore-unknown=true {{ files }}

#----------------------------------------------------------------------
# Release binary.
build:
    cargo build --release --locked -p cliptoo

#----------------------------------------------------------------------
# Print the changelog for a tag (`just changelog v1.2.3`).
changelog at:
    cog changelog --at {{ at }}

#----------------------------------------------------------------------
# Everything CI checks, plus workflow lint.
check: check-release workflows

#----------------------------------------------------------------------
# Lint, format check, conventions, tests and build.
check-release: lint format-check conventions test build

#----------------------------------------------------------------------
# Remove build artifacts and installed dependencies.
clean:
    cargo clean
    rm -rf .pkg website/dist website/public/assets node_modules

#----------------------------------------------------------------------
# Verify a commit message file, as the commit-msg hook passes it.
commit-check file *args:
    cog verify --file {{ file }} {{ args }}

#----------------------------------------------------------------------
# Verify commit messages in a range (`just commits origin/main..HEAD`).
commits range="origin/main..HEAD":
    cog check {{ range }}

#----------------------------------------------------------------------
# Fail if the conventions header, recipe order or dividers differ.
conventions:
    #!/bin/sh
    set -eu
    head -15 justfile | grep -qx '# --- end just conventions -----------------------------------------------------------' || {
        echo "conventions header missing or moved" >&2
        exit 1
    }
    recipes=$(awk '/^[a-z][a-z0-9-]*( |:)/ { sub(/[ :].*/, ""); if ($0 != "default") print }' justfile)
    printf '%s\n' "$recipes" | LC_ALL=C sort -c || {
        echo "justfile recipes are not sorted" >&2
        exit 1
    }
    [ "$(grep -c '^#----------------------------------------------------------------------$' justfile)" -eq "$(awk '/^[a-z][a-z0-9-]*( |:)/ { sub(/[ :].*/, ""); print }' justfile | wc -l)" ] || {
        echo "every recipe needs one divider" >&2
        exit 1
    }

#----------------------------------------------------------------------
# .deb into target/debian/ (needs cargo-deb).
deb: build
    cargo deb -p cliptoo --no-build

#----------------------------------------------------------------------
# Report which tools the recipes need are missing.
doctor:
    #!/bin/sh
    set -u
    missing=0
    for tool in git cog just cargo rustc bun slint-lsp actionlint zizmor typos shfmt taplo yamlfmt; do
        if command -v "$tool" >/dev/null 2>&1; then
            printf 'ok      %s\n' "$tool"
        else
            printf 'MISSING %s\n' "$tool"
            missing=1
        fi
    done
    exit "$missing"

#----------------------------------------------------------------------
# Rewrite Rust and Slint formatting.
format: format-config
    cargo fmt --all
    slint-lsp format -i src/ui/ui/*.slint

#----------------------------------------------------------------------
# Fail if anything needs formatting.
format-check: format-config-check
    cargo fmt --all -- --check

#----------------------------------------------------------------------
# Slint formatting over a file list, as the pre-commit hook passes it.
format-slint-staged *files:
    slint-lsp format -i {{ files }}

#----------------------------------------------------------------------
# Create Cargo.lock.
init:
    cargo fetch

#----------------------------------------------------------------------
# Install to /usr/local, where a later `pacman -U` cannot conflict.
install: build
    sudo install -Dm755 target/release/cliptoo /usr/local/bin/cliptoo
    sudo install -Dm644 packaging/cliptoo.desktop /usr/local/share/applications/cliptoo.desktop
    sudo install -Dm644 src/ui/assets/cliptoo.svg /usr/local/share/icons/hicolor/scalable/apps/cliptoo.svg

#----------------------------------------------------------------------
# Clippy, warnings as errors.
lint:
    typos .
    cargo clippy --locked --workspace --all-targets -- -D warnings

#----------------------------------------------------------------------
# typos over a file list, as the pre-commit hook passes it (--force-exclude keeps the _typos.toml exclusions).
lint-typos-staged *files:
    typos --force-exclude {{ files }}

#----------------------------------------------------------------------
# Preview dependency updates above the semver ranges.
outdated:
    cargo outdated -w

#----------------------------------------------------------------------
# Arch package from packaging/PKGBUILD.
package: build
    # Wipe the whole tree, not just the tarballs: makepkg leaves pkg/ and src/
    # behind (~47 MB of extracted binary) and only overwrites the same version,
    # so stale bundles accumulate and `pacman -U .pkg/cliptoo-*.pkg.tar.zst`
    # then fails with "duplicate target".
    rm -rf .pkg
    mkdir -p .pkg
    cp packaging/PKGBUILD .pkg/
    cd .pkg && makepkg -f --nodeps --noconfirm

#----------------------------------------------------------------------
# Bump, commit, tag and push the version from conventional commits.
release:
    cog bump --auto

#----------------------------------------------------------------------
# Bump to an explicit version (`just release-version 1.2.3`).
release-version version:
    cog bump --version {{ version }}

#----------------------------------------------------------------------
# .rpm into target/generate-rpm/ (needs cargo-generate-rpm).
rpm: build
    cargo generate-rpm -p src/ui

#----------------------------------------------------------------------
# Debug build and run.
run:
    cargo run

#----------------------------------------------------------------------
# Remove build artifacts older than two weeks.
sweep:
    cargo sweep --time 14

#----------------------------------------------------------------------
# Workspace tests.
test:
    cargo test --locked --workspace

#----------------------------------------------------------------------
# Do not run: the extractor thrashes RAM and can leave the catalog at 0 bytes.
translations:
    #!/usr/bin/env bash
    set -euo pipefail
    # Add .po entries by hand until a fixed extractor is confirmed against a copy
    # with an explicit memory cap.
    po=src/ui/lang/en/LC_MESSAGES/cliptoo.po
    size="$(stat -c%s "$po" 2>/dev/null || echo 0)"
    # A clean catalog is ~26 KB; anything near this is the reference-list blowup.
    test "$size" -lt 200000 || { echo "$po is not a clean catalog; restore it from git first"; exit 1; }
    command -v slint-tr-extractor >/dev/null || cargo install slint-tr-extractor
    cp -f "$po" "$po.tmp" 2>/dev/null || : > "$po.tmp"
    version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
    # -j keeps existing msgstr; -o is truncated before extracting, so replace the
    # catalog only once the complete, deduplicated output exists.
    join=""
    [ -s "$po" ] && join="-j"
    slint-tr-extractor $join -d cliptoo --package-name cliptoo --package-version "$version" -o "$po.tmp" src/ui/ui/*.slint
    # -j appends the newly found references behind the ones already present, so
    # every run doubles them; collapse the duplicates.
    awk '!(/^#: / && $0 == prev) { print } { prev = $0 }' "$po.tmp" > "$po.new"
    mv "$po.new" "$po"
    rm -f "$po.tmp"

#----------------------------------------------------------------------
# Remove the /usr/local install.
uninstall:
    sudo rm -f /usr/local/bin/cliptoo /usr/local/share/applications/cliptoo.desktop /usr/local/share/icons/hicolor/scalable/apps/cliptoo.svg

#----------------------------------------------------------------------
# Refresh dependencies to the latest versions and their lockfiles.
update:
    cargo upgrade && cargo update --verbose
    bun update --latest

#----------------------------------------------------------------------
# Live website rendered from README.md.
website:
    bun run website

#----------------------------------------------------------------------
# Static site in website/dist, the command the Pages workflow runs.
website-build:
    bun run website:build

#----------------------------------------------------------------------
# Lint workflows with actionlint and zizmor (auditor persona).
workflows:
    actionlint
    zizmor --offline --persona=auditor .github/workflows

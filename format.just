# Format shell, TOML and YAML files.
format-config:
    files=$(git ls-files '*.sh'); [ -z "$files" ] || shfmt -w $files
    taplo fmt
    yamlfmt -gitignore_excludes .

# Fail if shell, TOML or YAML files need formatting.
format-config-check:
    files=$(git ls-files '*.sh'); [ -z "$files" ] || shfmt -d $files
    taplo fmt --check
    yamlfmt -lint -gitignore_excludes .

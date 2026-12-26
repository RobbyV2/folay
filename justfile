@default:
    just --list

# Everything CI checks on this system
check: lint test

lint:
    cargo fmt --check
    taplo fmt --check
    cargo clippy --all-targets -- -D warnings

test *ARGS:
    cargo test {{ ARGS }}

fmt:
    cargo fmt
    taplo fmt

# Licences, advisories and origins of the dependencies
deny:
    cargo deny check

# Install the git hooks
setup:
    pre-commit install

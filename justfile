[private]
default:
    @just --list --unsorted

# Run the contribution checks.
check:
    python3 .github/scripts/check-dependency-sources.py
    python3 .github/scripts/check-review-evidence.py
    python3 .github/scripts/check-new-settings.py --base origin/main
    python3 packaging/test-launchers.py
    cargo fmt --all --check
    bash .github/scripts/update-translations.sh --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo clippy --locked --all-targets --all-features -- -D warnings
    cargo test --locked --all-targets
    cargo test --locked --all-targets --all-features
    cargo test --locked --all-features --doc
    RUSTDOCFLAGS='-D warnings' cargo doc --locked --all-features --no-deps
    cd docs && bundle exec jekyll-vitepress build

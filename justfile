set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Format check, clippy and tests
test:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test

# Builds the editor's calc engine from src/text/calc.rs, commit the result with any change to the engine
wasm:
    # The panic locations name source paths, so the module holds no home directory
    RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$PWD=." cargo build --release --target wasm32-unknown-unknown --manifest-path calc-wasm/Cargo.toml
    gzip -9 -n -c calc-wasm/target/wasm32-unknown-unknown/release/calc_wasm.wasm > src/serve/ui/calc.wasm.gz

# Builds tests/fixtures/index/v<N> with the release at <commit>, so the fixture holds what that release wrote
fixture-index commit:
    #!/usr/bin/env bash
    set -euo pipefail
    root="$PWD"
    work=$(mktemp -d)
    trap 'git worktree remove --force "$work/src" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
    git worktree add --detach "$work/src" {{commit}}
    mkdir "$work/data"
    cat > "$work/brain.toml" <<TOML
    vault = "$root/tests/fixtures/vault"
    data_dir = "$work/data"

    [[sources]]
    name = "vault"
    path = "$root/tests/fixtures/vault/notes"
    glob = "**/*.md"
    scope = "global"
    read_only = false

    [[sources]]
    name = "personal"
    path = "$root/tests/fixtures/vault/personal"
    glob = "**/*.md"
    scope = "personal"
    read_only = false
    TOML
    (cd "$work/src" && CARGO_TARGET_DIR="$root/target/fixture-index" cargo run --quiet -- --config "$work/brain.toml" reindex)
    version=$(sqlite3 "$work/data/index.db" 'PRAGMA user_version')
    # A host with no models leaves vectors empty, so a chunk without one gets a stand-in
    for db in index personal; do
        sqlite3 "$work/data/$db.db" "INSERT OR IGNORE INTO vectors (chunk_id, model, dim, vec) SELECT id, 'fixture', 4, x'01020304' FROM chunks WHERE id NOT IN (SELECT chunk_id FROM vectors); PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;" >/dev/null
    done
    out="tests/fixtures/index/v$version"
    mkdir -p "$out"
    cp "$work/data/index.db" "$work/data/personal.db" "$out/"
    echo "wrote $out"

# Runs the code map eval (brain eval codemap) on a task file with this tree's brain, each agent in the sandbox, and writes its results table
codemap-eval tasks *args:
    cargo build --release --quiet
    target/release/brain eval codemap run --file {{tasks}} {{args}}

# On a GPU host, outside Docker: runs brain models bench from a brain image on the GPU. IMAGE is the image, MODELS its model cache on the host and ML_LOCK a lock other GPU jobs hold. Pass --vram-mb as in brain.toml, and --rerank <model> for each reranker to compare
bench-gpu-host *args:
    #!/usr/bin/env bash
    set -euo pipefail
    image="${IMAGE:?set IMAGE to the brain image to bench}"
    models="${MODELS:?set MODELS to the model cache folder on the host}"
    lock="${ML_LOCK:?set ML_LOCK to the lock file other GPU jobs hold}"
    work=$(mktemp -d)
    box=$(docker create "$image")
    trap 'docker rm "$box" >/dev/null || true; rm -rf "$work"' EXIT
    # The image's ld.so.conf names /opt/gpu/lib, so on the host the binary finds the CUDA build of ONNX Runtime through LD_LIBRARY_PATH
    docker cp "$box:/usr/local/bin/brain" "$work/brain"
    docker cp "$box:/opt/gpu/lib" "$work/lib"
    if docker ps --quiet --filter "ancestor=$image" | grep -q .; then
        echo "a running brain holds part of the card, so the vram_mb columns and the arena are shared with it" >&2
    fi
    # A GPU job holds the lock while it runs, so the bench never starts beside one and none starts beside the bench
    status=0
    flock --nonblock --conflict-exit-code 75 "$lock" env LD_LIBRARY_PATH="$work/lib" FASTEMBED_CACHE_DIR="$models" "$work/brain" models bench {{args}} || status=$?
    if [ "$status" = 75 ]; then
        echo "another GPU job holds $lock, run the bench after it" >&2
    fi
    exit "$status"

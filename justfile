# Rewind M0 is Linux-only (user namespaces + overlayfs), so on macOS everything runs in a
# Linux container as your own (non-root) uid. seccomp=unconfined because Docker's default
# profile blocks unshare(2)/mount(2), which the sandbox itself needs.
docker := "docker run --rm --security-opt seccomp=unconfined --tmpfs /tmp:exec --user $(id -u):$(id -g) -e HOME=/tmp -e CARGO_HOME=/src/target/linux/cargo -e CARGO_TARGET_DIR=/src/target/linux -v \"$PWD\":/src -w /src"
image := "rust:slim"

# Run the integration tests in Linux
test:
    {{docker}} {{image}} cargo test

# Linux shell with `rewind` on PATH. There are no backend services; this is the whole local stack.
dev:
    {{docker}} -it {{image}} bash -c 'cargo build -q && export PATH=/src/target/linux/debug:$PATH && cd /tmp && exec bash'

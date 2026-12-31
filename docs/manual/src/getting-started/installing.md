# Installing acetone

acetone ships as a **single binary**. You install the `acetone` command, and
every graph you work with is an ordinary directory on disk. No server has to be
running. If another program is to use a graph through a socket, the same binary
can serve it: see [`acetone serve`](../reference/cli.md#acetone-serve).

There are three ways to get it.

## Homebrew (macOS and Linux)

The [`curvelogic/tap`](https://github.com/curvelogic/homebrew-tap) tap carries
a binary formula for every supported platform (Apple Silicon and Intel macOS,
x86-64 and ARM Linux):

```sh
brew install curvelogic/tap/acetone
```

## Release binaries

Every release on the
[GitHub Releases page](https://github.com/curvelogic/acetone/releases)
attaches a `.tar.gz` per target, each with a matching `.sha256` checksum file:

| Archive suffix | Platform |
|---|---|
| `x86_64-unknown-linux-musl` | Linux, x86-64 — statically linked, no libc dependency |
| `aarch64-unknown-linux-musl` | Linux, ARM64 — statically linked, no libc dependency |
| `aarch64-apple-darwin` | macOS, Apple Silicon |
| `x86_64-apple-darwin` | macOS, Intel |

The Linux binaries are fully static (musl), so they run on any distribution
without further dependencies. Each archive contains the `acetone` binary at
its root. This fetches the current release, here for an Apple Silicon Mac (change
`target` for another platform):

```sh
releases=https://github.com/curvelogic/acetone/releases
version=$(curl -sI "$releases/latest" | tr -d '\r' | sed -n 's|^[Ll]ocation:.*/tag/||p')
target=aarch64-apple-darwin
archive=acetone-$version-$target.tar.gz
curl -LO "$releases/download/$version/$archive"
curl -LO "$releases/download/$version/$archive.sha256"
shasum -a 256 -c "$archive.sha256"
tar xzf "$archive"
install -m 755 acetone ~/.local/bin/    # or anywhere on your PATH
```

## Building from source

acetone is a standard Cargo workspace; a release build needs nothing beyond a
Rust toolchain (Rust 1.96 or later):

```sh
git clone https://github.com/curvelogic/acetone
cd acetone
cargo build --release --bin acetone     # binary at target/release/acetone
```

The library crates are not yet published to crates.io — building from source
means building the repository. If you want acetone as a Rust *library* rather
than a CLI, see [the library API](../reference/library-api.md).

## Verify the installation

```sh
acetone --version
```

This prints the version you installed. The
[releases page](https://github.com/curvelogic/acetone/releases) says what is
current. `acetone --help` lists every command, in the groups that the
[CLI reference](../reference/cli.md) follows. This manual is built from the
`main` branch, so it can describe something that is not in a release yet; the
[changelog](https://github.com/curvelogic/acetone/blob/main/CHANGELOG.md) lists
that under *Unreleased*.

## The `--repo` convention

Every command takes `--repo <path>`, naming the repository to operate on — or
**any subdirectory of it**: like `git -C`, acetone discovers the enclosing
repository by walking up parent directories. The default is the current
directory, so in practice you `cd` into a repository and type plain commands,
exactly as you would with git:

```sh
acetone status                  # the repository enclosing the current directory
acetone --repo ~/graphs/assets status   # a repository somewhere else
```

The one exception is `init`, which takes an optional `PATH` argument for the
directory to create the repository in and ignores `--repo` when given one.

## One thing to know before you start

An acetone repository *is* a git repository. Its history is a real git commit
graph, and backup and transport are plain git: `git clone`, `git push` and
`git fetch`, against any git remote — the remote need not know acetone exists.
That is why acetone has no push, fetch or clone of its own. What git must **not**
be used for is writing: `commit`, `merge`, `checkout` and friends go through
acetone, since only acetone sees the workspace and can merge two graphs. That
includes the second half of a pull: run `git fetch`, then
[`acetone merge refs/remotes/origin/main`](../reference/cli.md#relationship-to-git).
`acetone --help` ends with a summary of
this division of labour.

Next: [create your first graph](first-graph.md).

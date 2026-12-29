# Installing mdroots

Prebuilt binaries are published for macOS (Apple silicon) and Linux (`x86_64`, `aarch64`).

## Homebrew (macOS and Linux)

```sh
brew install martintrojer/tap/mdroots
```

## Debian 12+ and Ubuntu 22.04+ (APT)

```sh
curl -fsSL https://martintrojer.github.io/apt/martintrojer.gpg | sudo tee /usr/share/keyrings/martintrojer.gpg >/dev/null
cat <<'EOF' | sudo tee /etc/apt/sources.list.d/martintrojer.sources >/dev/null
Types: deb
URIs: https://martintrojer.github.io/apt
Suites: stable
Components: main
Signed-By: /usr/share/keyrings/martintrojer.gpg
EOF
sudo apt update && sudo apt install mdroots
```

Individual `.deb` packages are also attached to each [GitHub release](https://github.com/martintrojer/mdroots/releases).

## Fedora and EPEL 9/10 (Copr)

```sh
sudo dnf copr enable martintrojer/mdroots
sudo dnf install mdroots
```

EPEL 9 uses the static musl build automatically (glibc 2.34); Fedora and EPEL 10 use the glibc build.

## Arch Linux (Pacman)

Signed binary packages (`x86_64` and `aarch64`), compatible with `pacman`, `paru`, and `yay`:

```sh
curl -fsSL https://martintrojer.github.io/arch/martintrojer.asc | sudo pacman-key --add -
sudo pacman-key --lsign-key 93E2ECB818B105C553936FE2D588210C663CD427
cat <<'EOF' | sudo tee -a /etc/pacman.conf >/dev/null

[martintrojer]
Server = https://martintrojer.github.io/arch/$arch
EOF
sudo pacman -Syu mdroots
```

## mise

```sh
mise use -g github:martintrojer/mdroots   # latest release
mise up github:martintrojer/mdroots       # update later
```

[mise](https://mise.jdx.dev) holds back releases younger than 24 hours by default (`minimum_release_age`), so within a day of a release name the version: `mise use -g github:martintrojer/mdroots@<version>`.

On Linux with glibc older than 2.35 (EL9, Debian 11) or musl hosts, use the static build:

```sh
mise use -g "github:martintrojer/mdroots[matching=musl]"
```

## Nix (Linux and macOS)

Use `github:martintrojer/mdroots/vVERSION` to pin a release:

```sh
nix profile install github:martintrojer/mdroots
```

`flake.nix` provides `mdroots`, `mdroots-debug`, an overlay (`overlays.default`), and a dev shell (`nix develop`).

## Cargo (from source)

```sh
cargo install --locked mdroots-cli   # the `mdroots` binary (server + CLI)
cargo add mdroots                    # the library
```

## Release tarballs

Prebuilt `.tar.gz` archives (`gnu`, static `musl`, and `aarch64-apple-darwin`) with `SHA256SUMS` are on the [releases page](https://github.com/martintrojer/mdroots/releases).

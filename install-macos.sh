#!/usr/bin/env bash
set -euo pipefail

project_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
prefix="${HOME}/.local"
modify_path=false

usage() {
  cat <<'EOF'
Usage: ./install-macos.sh [--prefix DIR] [--modify-path]

Build and install Adapack to DIR/bin (default: ~/.local/bin).
--modify-path  Add the install directory to your Zsh or Bash startup file.
--help         Show this help.
EOF
}

while (($#)); do
  case "$1" in
    --prefix)
      if (($# < 2)) || [[ -z "$2" || "$2" == --* ]]; then
        echo 'Error: --prefix requires a directory.' >&2
        exit 1
      fi
      prefix="$2"
      shift 2
      ;;
    --modify-path) modify_path=true; shift ;;
    -h|--help) usage; exit 0 ;;
    *) printf 'Error: unknown option %s\n' "$1" >&2; usage >&2; exit 1 ;;
  esac
done

if [[ "$(uname -s)" != Darwin ]]; then
  echo 'Error: this installer is intended for macOS.' >&2
  exit 1
fi

for tool in rustc cargo xcrun install; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    printf 'Error: %s is required.\n' "$tool" >&2
    echo 'Install Rust from https://rust-lang.org/install and Apple command-line tools with xcode-select --install.' >&2
    exit 1
  fi
done

if ! xcrun --find clang >/dev/null 2>&1; then
  echo 'Error: Apple command-line tools are required. Run xcode-select --install.' >&2
  exit 1
fi

rust_version="$(rustc --version)"
if [[ ! "$rust_version" =~ ^rustc\ ([0-9]+)\.([0-9]+)\. ]] ||
   (( BASH_REMATCH[1] < 1 || (BASH_REMATCH[1] == 1 && BASH_REMATCH[2] < 85) )); then
  printf 'Error: Rust 1.85 or newer is required; found %s.\n' "$rust_version" >&2
  exit 1
fi

[[ "$prefix" == /* ]] || prefix="$PWD/$prefix"
bin_dir="${prefix%/}/bin"

if [[ "$modify_path" == true ]]; then
  login_shell="${SHELL:-}"
  case "${login_shell##*/}" in
    zsh) shell_rc="${ZDOTDIR:-$HOME}/.zshrc" ;;
    bash)
      if [[ -f "$HOME/.bash_profile" ]]; then
        shell_rc="$HOME/.bash_profile"
      elif [[ -f "$HOME/.bash_login" ]]; then
        shell_rc="$HOME/.bash_login"
      elif [[ -f "$HOME/.profile" ]]; then
        shell_rc="$HOME/.profile"
      else
        shell_rc="$HOME/.bash_profile"
      fi
      ;;
    *) echo 'Error: --modify-path supports Zsh and Bash. Omit it to configure PATH manually.' >&2; exit 1 ;;
  esac
fi

echo 'Building Adapack...'
export CARGO_HOME="${CARGO_HOME:-$project_dir/.cargo-home}"
cargo build --manifest-path "$project_dir/Cargo.toml" --target-dir "$project_dir/target" --release --locked --bin adapack

binary="$project_dir/target/release/adapack"
if [[ ! -x "$binary" ]]; then
  echo 'Error: release executable not found. Check Cargo target configuration.' >&2
  exit 1
fi
mkdir -p "$bin_dir"
install -m 755 "$binary" "$bin_dir/adapack"
"$bin_dir/adapack" --help >/dev/null
printf 'Installed %s\n' "$bin_dir/adapack"

if [[ "$modify_path" == true ]]; then
  printf -v path_line 'export PATH=%q:"$PATH"' "$bin_dir"
  if ! grep -Fqx -- "$path_line" "$shell_rc" 2>/dev/null; then
    printf '\n%s\n' "$path_line" >> "$shell_rc"
    printf 'Updated %s. Open a new terminal to load it.\n' "$shell_rc"
  else
    printf 'PATH entry already present in %s.\n' "$shell_rc"
  fi
elif [[ ":$PATH:" != *":$bin_dir:"* ]]; then
  printf 'To use Adapack in this terminal, run\n  export PATH=%q:"$PATH"\n' "$bin_dir"
  echo 'For future terminals, add that line to your shell configuration.'
fi

echo 'Installation verified. Run adapack --help to get started.'

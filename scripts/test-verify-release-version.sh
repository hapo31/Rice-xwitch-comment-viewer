#!/usr/bin/env bash
set -euo pipefail

repo_dir="$(mktemp -d)"
trap 'rm -rf "${repo_dir}"' EXIT

mkdir -p "${repo_dir}/src-tauri"
printf '{"version":"1.2.3"}\n' > "${repo_dir}/package.json"
printf '[package]\nname = "rice"\nversion = "1.2.3"\n' > "${repo_dir}/src-tauri/Cargo.toml"
printf '{"version":"1.2.3"}\n' > "${repo_dir}/src-tauri/tauri.conf.json"

cat > "${repo_dir}/src-tauri/Cargo.lock" <<'LOCK'
version = 4

[[package]]
name = "example-dependency"
version = "1.0.0"

[[package]]
name = "rice"
version = "1.2.3"
LOCK

git -C "${repo_dir}" init --quiet
git -C "${repo_dir}" add package.json src-tauri/Cargo.toml src-tauri/Cargo.lock src-tauri/tauri.conf.json
git -C "${repo_dir}" -c user.name=test -c user.email=test@example.invalid commit --quiet -m fixture

printf '{"version":"1.2.4"}\n' > "${repo_dir}/package.json"
sed -i 's/1\.2\.3/1.2.4/' "${repo_dir}/src-tauri/Cargo.toml"
printf '{"version":"1.2.4"}\n' > "${repo_dir}/src-tauri/tauri.conf.json"

if RICE_RELEASE_ROOT="${repo_dir}" "$PWD/scripts/verify-release-version.sh" 1.2.4 --tag v1.2.4; then
  echo "エラー: 古い Cargo.lock の version を検出できませんでした。" >&2
  exit 1
fi

sed -i 's/1\.2\.3/1.2.4/' "${repo_dir}/src-tauri/Cargo.lock"
RICE_RELEASE_ROOT="${repo_dir}" "$PWD/scripts/verify-release-version.sh" 1.2.4 --tag v1.2.4 --changed-from HEAD

sed -i 's/1\.0\.0/1.0.1/' "${repo_dir}/src-tauri/Cargo.lock"
if RICE_RELEASE_ROOT="${repo_dir}" "$PWD/scripts/verify-release-version.sh" 1.2.4 --changed-from HEAD; then
  echo "エラー: Cargo.lock の依存更新を検出できませんでした。" >&2
  exit 1
fi
sed -i 's/1\.0\.1/1.0.0/' "${repo_dir}/src-tauri/Cargo.lock"

if RICE_RELEASE_ROOT="${repo_dir}" "$PWD/scripts/verify-release-version.sh" 1.2.4 --tag v1.2.5; then
  echo "エラー: tag の不一致を検出できませんでした。" >&2
  exit 1
fi

printf '{"version":"1.2.5"}\n' > "${repo_dir}/package.json"
if RICE_RELEASE_ROOT="${repo_dir}" "$PWD/scripts/verify-release-version.sh" 1.2.4 --tag v1.2.4; then
  echo "エラー: manifest version の不一致を検出できませんでした。" >&2
  exit 1
fi

printf 'release version verification tests passed\n'

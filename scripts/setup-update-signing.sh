#!/usr/bin/env bash
# 업데이트 서명 키를 만들고 등록하는 스크립트. 저장소 루트에서 한 번만 실행한다.
#   1. minisign 키 생성 (비밀 키는 이 컴퓨터의 KEY_FILE에만 저장)
#   2. main에서만 쓸 수 있는 release-signing 환경을 만들고 비밀값 등록
#   3. 공개 키를 현재 브랜치에 커밋하고 푸시
set -euo pipefail

REPO="Ba-koD/keyviewer"
PUB="src-tauri/update-signing.pub"
KEY_FILE="${KEY_FILE:-$HOME/keyviewer-update.key}"

fail() { printf '실패: %s\n' "$*" >&2; exit 1; }

[ -f "$PUB" ] || fail "저장소 루트에서 실행하세요."
command -v gh >/dev/null || fail "gh 명령이 필요합니다."
gh auth status >/dev/null 2>&1 || fail "gh auth login을 먼저 실행하세요."
if ! command -v minisign >/dev/null; then
  command -v brew >/dev/null || fail "minisign을 먼저 설치하세요."
  brew install minisign
fi
[ ! -e "$KEY_FILE" ] || fail "$KEY_FILE 파일이 이미 있습니다. 덮어쓰지 않습니다."
if grep -qv '^untrusted comment:' "$PUB"; then
  fail "$PUB에 이미 키가 있습니다. 바꾸면 기존 사용자가 앱에서 업데이트할 수 없습니다."
fi

# 커밋할 이름이 없으면 이 저장소에만 GitHub 계정 정보로 설정
if [ -z "$(git config user.email || true)" ]; then
  git config user.name "$(gh api user --jq .login)"
  git config user.email "$(gh api user --jq '"\(.id)+\(.login)@users.noreply.github.com"')"
fi

read -r -s -p "새 서명 키의 비밀번호: " password; echo
read -r -s -p "한 번 더: " again; echo
[ -n "$password" ] || fail "비밀번호가 비어 있습니다."
[ "$password" = "$again" ] || fail "비밀번호가 서로 다릅니다."

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
(umask 077; printf '%s\n%s\n' "$password" "$password" | minisign -G -p "$tmp/key.pub" -s "$KEY_FILE" >/dev/null)

# 등록하기 전에 키와 비밀번호로 실제 서명이 되는지 확인
echo test > "$tmp/file"
printf '%s\n' "$password" | minisign -S -s "$KEY_FILE" -m "$tmp/file" >/dev/null
minisign -V -q -p "$tmp/key.pub" -m "$tmp/file"

gh api -X PUT "repos/$REPO/environments/release-signing" \
  -F 'deployment_branch_policy[protected_branches]=false' \
  -F 'deployment_branch_policy[custom_branch_policies]=true' >/dev/null
policies="repos/$REPO/environments/release-signing/deployment-branch-policies"
if [ -z "$(gh api "$policies" --jq '.branch_policies[] | select(.name == "main") | .name')" ]; then
  gh api -X POST "$policies" -f name=main >/dev/null
fi
gh secret set UPDATE_SIGNING_KEY -R "$REPO" --env release-signing < "$KEY_FILE"
printf '%s' "$password" | gh secret set UPDATE_SIGNING_PASSWORD -R "$REPO" --env release-signing

cp "$tmp/key.pub" "$PUB"
git add "$PUB"
git commit -m "Security: Add update signing key" -m "- 앱이 서명된 업데이트만 설치하도록 공개 키 추가" -- "$PUB"
git push

echo
echo "완료. $KEY_FILE 파일과 비밀번호를 비밀번호 관리자에 백업하세요."
echo "잃어버리면 기존 사용자는 앱 안에서 업데이트할 수 없습니다."

# 업데이트 서명 가이드

앱 내 업데이트는 minisign 서명이 맞는 파일만 설치합니다. 비밀 키는 GitHub의 `release-signing` 환경에만 두고, 공개 키는 앱에 넣습니다.

- 공개 키: `src-tauri/update-signing.pub`
- 비밀 키: 환경 비밀값 `UPDATE_SIGNING_KEY`, 비밀번호는 `UPDATE_SIGNING_PASSWORD`
- 서명 작업: `.github/workflows/tauri-build.yml`의 `sign`

공개 키나 비밀 키가 없으면 `sign`이 실패하고, 기존 릴리스는 그대로 남습니다.

## 처음 한 번: 키 만들기

macOS는 `brew install minisign`, Ubuntu는 `sudo apt install minisign`으로 설치합니다. 저장소 루트에서 실행하세요.

```bash
# 1. 키 만들기 (비밀번호 입력)
minisign -G -f -p src-tauri/update-signing.pub -s ~/keyviewer-update.key

# 2. main에서만 쓸 수 있는 환경 만들기
gh api -X PUT repos/Ba-koD/keyviewer/environments/release-signing \
  -F 'deployment_branch_policy[protected_branches]=false' \
  -F 'deployment_branch_policy[custom_branch_policies]=true'
gh api -X POST repos/Ba-koD/keyviewer/environments/release-signing/deployment-branch-policies -f name=main

# 3. 비밀값 등록 (비밀번호는 물어볼 때 입력)
gh secret set UPDATE_SIGNING_KEY --env release-signing < ~/keyviewer-update.key
gh secret set UPDATE_SIGNING_PASSWORD --env release-signing
```

마지막으로 바뀐 `src-tauri/update-signing.pub`만 커밋합니다. `~/keyviewer-update.key`는 비밀번호 관리자처럼 저장소 밖의 안전한 곳에 보관하세요.

## 키를 잃어버렸거나 유출됐을 때

이미 설치된 앱은 옛 공개 키만 믿습니다. 새 키로 바꾸면 기존 사용자는 앱 안에서 업데이트할 수 없고, 새 버전을 직접 받아야 합니다. 비밀 키를 꼭 백업하세요.

## 직접 확인하기

```bash
minisign -V -p src-tauri/update-signing.pub -m KBQV-linux-x64
```

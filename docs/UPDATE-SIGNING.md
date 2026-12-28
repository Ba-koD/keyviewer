# 업데이트 서명 가이드

앱 내 업데이트는 minisign 서명이 맞는 파일만 설치합니다. 비밀 키는 GitHub의 `release-signing` 환경에만 두고, 공개 키는 앱에 넣습니다.

- 공개 키: `src-tauri/update-signing.pub`
- 비밀 키: 환경 비밀값 `UPDATE_SIGNING_KEY`, 비밀번호는 `UPDATE_SIGNING_PASSWORD`
- 서명 작업: `.github/workflows/tauri-build.yml`의 `sign`

공개 키나 비밀 키가 없으면 `sign`이 실패하고, 기존 릴리스는 그대로 남습니다.

## 처음 한 번: 키 만들기

저장소 루트에서 실행하고 새 비밀번호를 입력합니다. `gh` 로그인이 필요하고, macOS에서는 minisign도 자동으로 설치합니다.

```bash
bash scripts/setup-update-signing.sh
```

이 스크립트가 키를 만들고, main에서만 쓸 수 있는 `release-signing` 환경에 비밀값을 등록한 뒤, 공개 키를 커밋해 푸시합니다. 비밀 키는 `~/keyviewer-update.key`에 남으니 비밀번호와 함께 비밀번호 관리자에 백업하세요.

키는 Ed25519 형식이어야 합니다. minisign 2의 기본 키는 `sign` 작업이 쓰는 Ubuntu의 minisign으로 서명할 수 없습니다. 스크립트와 테스트가 공개 키가 `RW`로 시작하는지 확인합니다.

## 키를 잃어버렸거나 유출됐을 때

이미 설치된 앱은 옛 공개 키만 믿습니다. 새 키로 바꾸면 기존 사용자는 앱 안에서 업데이트할 수 없고, 새 버전을 직접 받아야 합니다. 비밀 키를 꼭 백업하세요.

## 직접 확인하기

```bash
minisign -V -p src-tauri/update-signing.pub -m KBQV-linux-x64
```

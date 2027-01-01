# Penny Chart 4.2.1 (소스)

주식·코인 차트 프로그램의 윈도우용 소스입니다. Tauri 2(Rust)와 JavaScript로 만들었습니다.

> **오픈소스 · AGPL-3.0.** 범위별 라이선스는 [LICENSING.md](LICENSING.md)에 있습니다.
> 이 코드를 그대로 묶은 설치 파일은 [Releases](https://github.com/koala-1234/penny-chart-source/releases)에 있습니다.

## 빌드 (Windows 10/11)

준비물: Rust(stable, MSVC), Node.js 20 이상, Visual Studio C++ 빌드 도구, `cargo install tauri-cli`

```powershell
node scripts/pack.cjs
cd src-tauri
cargo tauri build --config ../pack/tauri.pack.json
```

설치 파일은 `src-tauri/target/release/bundle/nsis/`에 생깁니다.

개발자가 아니라면 AI에게 점검과 빌드를 맡길 수 있습니다. 그대로 붙여 넣는 지시문은 [홈페이지](https://penny-chart.dorytossy.workers.dev/#open)에 있습니다.

## 폴더

| 폴더 | 내용 |
|---|---|
| `src-tauri` | 앱 본체(창, 시세·증권사 연결, 저장, 보안) |
| `rust-core` | 계산과 자료 처리 |
| `renderer` | 화면 |
| `rust-host`, `*preload.cjs` | 화면과 앱을 잇는 코드 |
| `brokers` | 대신증권 연결용 파이썬 코드 |

## 애드온

지표와 보조창을 앱을 다시 빌드하지 않고 추가할 수 있습니다. 만드는 법은 [docs/ADDONS.md](docs/ADDONS.md), 예제는 `examples/addons`에 있습니다.

## 알아두실 점

- 이동평균, RSI, MACD 같은 기본 지표만 들어 있습니다. 다른 지표는 Pine·JavaScript 코드나 애드온으로 추가합니다.
- 휴대폰 연결용 중계 서버 주소가 비어 있습니다. 직접 운영하는 서버가 있으면 `PENNY_RELAY_URL` 환경 변수를 넣고 빌드합니다.
- 설치한 앱은 [공식 배포 저장소](https://github.com/koala-1234/penny-chart/releases)에서 새 버전을 확인합니다. 소스를 고쳐 직접 배포할 때는 `update-config.json`의 `owner`, `repo`, `publicKey`를 비우거나 자기 것으로 바꿔 주세요. 그대로 두면 고친 앱이 공식 버전으로 바뀔 수 있습니다.
- API 키는 들어 있지 않습니다. 앱 설정에서 각자 넣습니다.

## 라이선스

- 앱 코드: [AGPL-3.0](LICENSE). 누구나 쓰고, 고치고, 나눌 수 있습니다. 고친 앱을 나눠 주거나 웹 서비스로 운영하면 고친 소스도 AGPL-3.0으로 공개해야 합니다.
- 저작자 표시: 나눠 주거나 고쳐서 운영할 때 저작권 표시와 정보 화면의 "Based on Penny Chart" 한 줄을 남겨야 합니다. 자세한 내용은 [LICENSING.md](LICENSING.md)에 있습니다.
- `renderer/pine/libraries.mjs`에 담긴 Pine 라이브러리 원본 2개: MPL 2.0
- 차트 엔진(`renderer/vendor`, OpenAlgo Charts)과 TradingAgents에서 온 부분: Apache 2.0

그 밖의 타사 코드와 라이선스는 `NOTICE`와 `renderer/pine/THIRD-PARTY.md`에 있습니다.

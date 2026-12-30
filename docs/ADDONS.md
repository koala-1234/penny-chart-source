# 애드온 만들기

애드온은 지표와 보조창을 담은 `이름.penny-addon.json` 파일 하나입니다. 앱을 다시 빌드하지 않고 **옵션 > 애드온**에서 추가하고, 켜고 끄고, 삭제합니다.

예제: [추세 띠 지표](../examples/addons/trend-ribbon.penny-addon.json), [종목 메모 보조창](../examples/addons/symbol-note.penny-addon.json)

## 파일 모양

```json
{
  "format": "penny-addon/1",
  "manifest": {
    "id": "my-addon",
    "name": "내 애드온",
    "version": "1.0.0",
    "author": "만든이",
    "description": "무엇을 하는지",
    "minApp": "4.2.0",
    "permissions": ["chart.read"]
  },
  "indicators": [{ "id": "line", "name": "내 지표", "lang": "js", "code": "plot(ta.ema(close, 20), \"EMA\");" }],
  "panels": [{ "id": "main", "title": "내 보조창", "html": "<h1>안녕하세요</h1>" }]
}
```

| 항목 | 규칙 |
|---|---|
| `manifest.id` | 영문 소문자·숫자·하이픈 2~32자. 같은 id를 다시 설치하면 업데이트이고, 저장된 설정은 유지됩니다. |
| `version`, `minApp`, `maxApp` | `1.0.0` 형식. `minApp`·`maxApp`은 선택이며 맞지 않는 앱에서는 켜지지 않습니다. |
| `author`, `description` | 선택. 60자, 300자까지. |
| `indicators`, `panels` | 각각 10개까지, 합쳐서 하나 이상. 안쪽 `id`는 2~16자. |
| 크기 | 파일 2MB, 보조창 하나 512KB, js 코드 2만 자, pine 코드 20만 자. |

표에 없는 항목이 있으면 설치되지 않습니다.

## 지표

- `lang`은 `js` 또는 `pine`입니다. 문법은 앱의 **코드** 창에서 쓰는 것과 같습니다. 코드 창의 규칙 복사 버튼으로 전체 함수 목록을 볼 수 있습니다.
- `input(...)`으로 받은 값은 지표 설정창에 나타납니다.
- 설치할 때 시험 계산을 하고, 오류가 나면 설치하지 않습니다.
- 한 번 계산이 6초를 넘으면 중단됩니다.
- 설치한 지표는 지표 목록의 **애드온** 폴더에 있습니다.

## 보조창

`html`은 격리된 창에서 열립니다. 스크립트와 스타일은 그 안에 직접 적고, 그림은 `data:` 주소로 넣습니다.

| 함수 | 권한 | 결과 |
|---|---|---|
| `penny.chart()` | `chart.read` | 지금 차트의 `{symbol, exchange, interval}`. 차트가 없거나 보조창을 별도 창으로 떼면 `null` |
| `penny.onChart(f)` | `chart.read` | 처음 한 번과 종목·주기가 바뀔 때마다 `f`를 부름 |
| `penny.quotes(["NVDA"])` | `quotes.read` | `[{symbol, name, price, previousClose, changePercent, time}]`, 30종목까지 |
| `penny.candles(symbol, "1d", 200)` | `candles.read` | `{symbol, interval, bars: [{t,o,h,l,c,v}]}`, 2000봉까지. 지금 차트의 종목이면 차트 주기의 봉, 다른 종목이면 저장된 `1d` 또는 `1m` 봉 |
| `penny.openChart("NVDA")` | `symbols.open` | 차트에서 종목을 엶 |
| `penny.storage.get(key)`, `.set(key, value)` | `storage` | 애드온 전용 저장 공간, 64KB까지 |
| `penny.toast("글")` | 없음 | 짧은 알림 |
| `penny.lang`, `penny.theme`, `penny.onTheme(f)` | 없음 | `ko`/`en`, `dark`/`light` |

모든 함수는 `Promise`를 돌려주고(`onTheme`, `lang`, `theme` 제외), 권한이 없으면 오류가 납니다. 호출은 1초에 40번까지입니다.

라이트·다크에 맞는 색은 CSS 변수로 제공합니다: `--bg` `--fg` `--dim` `--line` `--card` `--up` `--down`.

## 막혀 있는 것

주문, 계좌, API 키, 컴퓨터의 파일, 인터넷에 접근하는 함수는 없습니다. 보조창 화면에는 외부 통신을 막는 보안 정책이 적용되고, 지표 코드는 화면이나 앱 기능이 없는 곳에서 계산만 합니다.

약 12초 동안 응답하지 않는 보조창은 앱이 닫고 "다시 열기" 버튼을 보여 줍니다. 파일이 손상된 애드온은 불러오지 않고 옵션 > 애드온에 이유를 표시합니다.

## 저장 위치

앱 사용자 데이터 폴더의 `addons`에 있습니다. `installed`는 설치한 파일, `state.json`은 켜짐 상태, `data`는 보조창이 저장한 값입니다. 애드온은 앱 백업과 기기 간 동기화에 아직 포함되지 않습니다.

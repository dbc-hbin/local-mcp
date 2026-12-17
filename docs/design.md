# Local MCP 설계

상태: [로컬 실행과 설정](../README.md). 이 문서의 목표와 실제 계정 연결 검증은 구분한다. 배포 대상은 Apple Silicon Mac이며 원격 연결에 필요한 키와 공개 도메인을 포함하지 않는다.

## 1. 한 사람이 여러 계정에서 같은 작업을 이어간다

ChatGPT 계정 A에서 빌드를 시작한다. 계정 B나 Gemini에서 작업 목록을 조회하고 같은 ID로 출력을 읽는다. A의 터널을 재시작해도 빌드는 계속된다. 다른 계정에서 결과를 확인하기 위해 명령을 다시 실행할 필요가 없다.

**결정:** 사용자는 한 명이다. 계정은 각각의 접속 경로다. 활성 계정을 전환하거나 계정마다 도구 엔진을 복제하지 않는다.

| 공유하는 것 | 따로 관리하는 것 |
| --- | --- |
| 승인한 루트, 전역 권한, 프로젝트, 터미널, 작업 장부, 캐시, 외부 MCP 연결 | 연결 이름, 터널 ID, 인증 정보, 연결 세대, 상태, 재연결 일정 |
| 작업 ID로 선택한 결과와 저장 값, 허용된 데스크톱과 브라우저 | 호출별 VM, 현재 작업 디렉터리, 출력 수집 위치, 취소 신호 |

프로젝트를 공유해도 다른 호출의 현재 디렉터리를 바꾸지 않는다. 실행 중인 셸의 디렉터리와 환경은 해당 셸에 속한다. 계정이나 연결 이름은 작업 소유자를 대신하지 않는다.

## 2. 한 데몬에 여러 연결을 붙인다

```text
ChatGPT A ── OpenAI Secure MCP Tunnel A ──┐
ChatGPT B ── OpenAI Secure MCP Tunnel B ──┤
Gemini Web ── HTTPS + OAuth ──────────────┤
로컬 클라이언트 ── lmcp stdio ────────────┤
                                         ▼
                          Local MCP (local-mcp)
                            exec_read / exec
                                   │
                            QuickJS 코드 모드
                    tool / computer / browser / mcp
                                   │
                     Rust 실행 커널과 공통 도구 목록
                         │                    │
                   작업·프로세스 관리     SQLite·결과 파일

lmcp CLI ── 로컬 전용 관리 소켓 ── 데몬 설정·연결 관리
```

- **ChatGPT:** 터널 ID와 런타임 API 키를 여러 쌍 등록한다. 각 터널을 독립적으로 연결하고 같은 도구 엔진에 전달한다. API 키는 터널을 운용하는 자격 증명이며 호출자의 ChatGPT 신원을 증명하지 않는다. 사용자가 허용한 계정만 터널에 접근하도록 제공자 측 권한도 제한한다.
- **Gemini Web:** 고정 HTTPS 주소의 `/mcp`에 무상태 Streamable HTTP를 제공한다. OAuth 2.1, PKCE S256, 보호 리소스와 인증 서버 메타데이터, 동적 클라이언트 등록, 대상 리소스 검증을 지원한다. 사용자 승인과 연결 해지는 CLI에서 관리한다. Tailscale Funnel, Cloudflare Tunnel, 직접 HTTPS를 검토한다. 임시 주소 변경 시 커넥터 재등록이 필요할 수 있다. [Google의 맞춤 앱 사용 조건](https://support.google.com/gemini/answer/17209137)은 배포 전에 다시 확인한다.
- **Gemini CLI, Claude Desktop, OMP 등:** `lmcp stdio`가 기존 데몬에 요청을 전달한다. 클라이언트마다 실행 엔진이나 DB를 새로 열지 않는다. 표준 출력은 MCP 메시지에만 사용한다.
- **관리:** 설정, 키 교체, 연결 추가·삭제는 로컬 관리 소켓으로만 처리한다. 외부 MCP 라우트와 stdio 브리지에는 관리 명령을 등록하지 않는다.

연결을 교체할 때 세대를 올린다. 이전 세대의 뒤늦은 상태 보고는 무시한다. 로컬 서버 준비, 터널 연결, 실제 클라이언트 호출 성공은 다른 상태로 표시한다. 네트워크가 복구돼도 이미 전달한 도구 요청을 자동 재실행하지 않는다.

## 3. 공개 MCP 도구는 두 개만 둔다

기존 Web GPT Agent의 Core, Desktop, Plugins를 **Local MCP** 커넥터 하나로 합친다. 두 도구는 같은 QuickJS 구현과 Rust 도구 목록을 사용한다. 요청 인자는 `{ "code": "..." }` 하나다.

| 공개 이름 | 허용 범위 | readOnlyHint | destructiveHint | idempotentHint | openWorldHint |
| --- | --- | --- | --- | --- | --- |
| `exec_read` | 파일·검색·도구 설명·상태 조회, 허가된 로컬 관찰 | true | false | false | false |
| `exec` | 위 기능과 권한이 있는 편집·셸·입력·외부 호출 | false | true | false | true |

힌트는 모델에게 주는 설명이다. Rust가 실제 하위 호출마다 진입점의 허용 목록과 현재 권한을 함께 검사한다. 셀이 양보한 뒤에도 원래 제한을 유지한다. 다른 `exec` 호출로 이전 셀의 권한을 올릴 수 없다.

`exec_read`에서는 임의 셸, 브라우저 JavaScript 실행, 탭 생성·이동, 입력, 외부 MCP 호출, 작업 취소, 출력 소비를 거부한다. 외부 연결을 새로 열지 않는 카탈로그 조회와 기존 결과의 비파괴적 조회는 허용한다. 네트워크 접근이 필요한 조회는 `exec`에서만 제공한다. 전역 읽기 전용 설정은 `exec`에도 적용한다.

### 코드 모드 실행 규칙

- 호출마다 새 QuickJS VM을 만든다. 실행 중인 셀은 양보해도 계속 실행하며 종료 후 VM을 해제한다. 셀마다 CPU, 메모리, 실제 경과 시간, 동시 하위 호출 수를 제한한다.
- 최상위 `await`, `Promise.all`, 제한된 타이머를 지원한다. Node.js 전역 객체, 임의 모듈 로딩, 파일시스템·네트워크 직접 접근은 제공하지 않는다.
- `text`, `image`, `audio`, `generatedImage`, `notify`로 명시한 값만 출력한다. JavaScript 반환값과 중간 결과는 자동 전송하지 않는다. `exit`은 셀을 종료한다.
- `searchTools`, `describeTool`, `describeNamespace`는 내부 함수다. 기본 도구는 짧은 시그니처를 먼저 제공하고 상세 JSON Schema는 필요할 때 읽는다.
- `store`와 `load`로 JSON 값을 공유한다. 작업별 이름 공간을 기본으로 하고 다른 계정에서도 같은 작업을 명시하면 읽을 수 있다. 공유 상태 변경은 `exec`에서만 허용한다.
- 로컬 도구 오류는 JavaScript 예외로 전달한다. 외부 MCP의 `isError`, `content`, `structuredContent`는 응답 데이터로 보존한다. 셀 실패는 이미 실행한 하위 작업의 롤백을 뜻하지 않는다.

## 4. 코딩 도구는 OMP 이름을 사용한다

공개 도구 수와 내부 도구 수를 구분한다. 모델이 셸 명령이나 치환 코드를 매번 작성할 필요가 없도록 자주 쓰는 기능을 남긴다. 네임스페이스는 단수형 `tool`이다.

| API | 역할 |
| --- | --- |
| `tool.read` | 파일·여러 줄 범위·디렉터리·문서·이미지·결과 URI 읽기 |
| `tool.write` | 파일 생성·전체 덮어쓰기, 프로세스 입력과 종료 |
| `tool.edit` | 정확한 문자열 단일·다중 치환 |
| `tool.apply_patch` | Codex 패치 문법으로 여러 파일 변경 |
| `tool.grep` | 문자열·정규식 검색 |
| `tool.glob` | 경로 패턴 탐색 |
| `tool.find` | 자연어 의미 검색. 선택 엔진이 준비된 경우에만 제공 |
| `tool.bash` | 명령 실행, PTY, 백그라운드 작업과 서비스 |
| `tool.todo` | 작업별 계획과 진행 상태 관리 |
| `tool.wait` | 백그라운드 프로세스나 작업 결과 수집 |

`find`를 일반 문자열 검색으로 대체하지 않는다. 기본 실행에는 별도 모델 API가 필요하지 않아야 한다. 아래 결과 필드와 인자 모양은 구현 전에 기존 WGPT의 관찰 가능한 동작과 대조한다.

```javascript
// exec_read: 독립적인 읽기는 병렬로 실행하고 필요한 결과만 출력한다.
const [files, matches] = await Promise.all([
  tool.glob({ path: "src/**/*.rs" }),
  tool.grep({ path: "src", pattern: "ExecutionKernel" })
]);
text({ files, hits: matches.hits.slice(0, 10) });
```

### 편집은 두 문법, 쓰기는 한 엔진

모델을 식별해 편집 도구를 강제하지 않는다. 단순 치환에는 `edit`을, 여러 파일의 추가·수정·이동·삭제에는 `apply_patch`를 선택할 수 있다. **Hashline을 사용하지 않는다.**

```javascript
// exec: 단일 치환. 기본값은 정확히 한 곳에 일치해야 한다.
await tool.edit({
  path: "src/config.rs",
  oldText: "const TIMEOUT: u64 = 30;",
  newText: "const TIMEOUT: u64 = 60;"
});
text(await tool.bash({ command: "cargo check" }));
```

```javascript
// exec: 한 파일의 여러 치환을 쓰기 전에 함께 검증한다.
await tool.edit({
  path: "settings.toml",
  edits: [
    { oldText: "retries = 2", newText: "retries = 3" },
    { oldText: "verbose = false", newText: "verbose = true" }
  ]
});
```

```javascript
// exec: 첫 번째 예시와 같은 변경을 Codex 문법으로 표현한 대안이다.
await tool.apply_patch({
  input: `*** Begin Patch
*** Update File: src/config.rs
@@
-const TIMEOUT: u64 = 30;
+const TIMEOUT: u64 = 60;
*** End Patch`
});
```

`edit`은 일치하지 않거나 여러 곳에 일치하면 쓰지 않는다. 여러 일치를 전부 바꿀 때만 `replaceAll: true`를 받는다. 다중 치환은 원본 기준으로 일치 위치를 계산하고 서로 겹치면 전체 요청을 거부한다.

`edit`, `apply_patch`, `write`는 입력 해석 이후 같은 쓰기 경로를 사용한다. 승인된 실제 경로와 대상 버전을 다시 확인하고 BOM·줄바꿈을 보존한다. 같은 파일을 다른 계정에서 수정해도 순서를 보장한다. 변경 계획 전체를 검증한 후 파일별로 교체한다. 여러 파일의 교체가 하나의 원자적 작업이라고 가정하지 않는다. 실패 시 이번 작업이 쓴 상태와 여전히 일치하는 경로만 복구하고 나머지는 충돌로 보고한다.

## 5. 도구 최적화와 결과 전달

| 대상 | 처리 원칙 |
| --- | --- |
| 읽기 | 작은 파일은 한 번 읽어 바이너리 판별, 줄 추출, 해시 계산에 재사용한다. 큰 파일은 스트리밍한다. 코드 구조 요약은 원문과 구분한다. |
| 경로 선택자 | `src/main.rs:30-80`, `src/main.rs:-50`, `src/main.rs:10-20,80-100`, `src/main.rs:raw`를 지원한다. 실제 동명 경로가 있으면 경로를 우선한다. |
| 검색 | Rust 네이티브 탐색, ignore 규칙, 컴파일한 정규식 재사용, 결정적인 결과 순서, 파일별 편중 방지, 검색 범위와 생략량 표시를 적용한다. |
| 페이지 조회 | 최초 검색 스냅샷을 커서로 읽는다. 만료되면 만료 사실을 알리고 몰래 재검색하지 않는다. 권한 변경 시 현재 접근 범위를 다시 확인한다. |
| 병렬 실행 | 독립 읽기와 서로 다른 대상 변경은 병렬로 처리한다. 실제 경로가 겹치는 읽기·쓰기, 동일 창 입력은 순서를 지킨다. 영향 범위가 불명확한 명령은 보수적으로 처리한다. |
| 출력 | UTF-8 경계를 보존한다. 큰 결과는 필요할 때만 임시 파일로 옮긴다. 미리보기에는 잘린 범위와 복구 가능 여부를 표시한다. |

기존 Core가 기본으로 전달하던 명시적 출력은 임의로 자르지 않는다. 12 MiB를 넘는 출력, 멀티바이트 문자, 명시한 미리보기 예산을 따로 검증한다. 도구 내부의 저장 한도와 전송 계층의 응답 한도를 구분한다. 클라이언트 한도로 전달할 수 없으면 완전한 응답처럼 표시하지 않는다.

## 6. 터미널, 셀, 작업 인계

`tool.bash`는 일반 파이프와 PTY를 지원한다. 같은 셸에서만 환경과 디렉터리를 이어간다. 명령의 종료 코드, 실행 중 여부, 출력 재조회 여부를 별도로 반환한다.

```javascript
// exec: 백그라운드 작업을 시작한다.
text(await tool.bash({ command: "cargo build --release &" }));
```

```javascript
// exec_read: 다른 계정에서도 작업과 출력을 소비하지 않고 확인한다.
text(await tool.read({ path: "proc://" }));
text(await tool.read({ path: "proc://123" }));
```

| 경로 또는 API | 동작 |
| --- | --- |
| `tool.write({ path: "proc://123", content: "yes\n" })` | 해당 프로세스의 표준 입력에 전달한다. 줄바꿈·빈 입력·원시 PTY 입력의 차이를 명세하고 검증한다. |
| `tool.write({ path: "proc://123/kill", content: "" })` | 해당 작업의 중단을 요청한다. 실제 종료 확인과 구분한다. |
| `local://123.log` | 보관한 대용량 출력의 범위를 읽는다. |
| `git://status`, `git://diff`, `git://log` | 현재 선택한 작업 디렉터리의 Git 상태를 읽는다. |
| `tool.wait` | 프로세스나 백그라운드 작업의 결과를 기다린다. |
| `wait(cell_id)` | 양보한 QuickJS 셀에서 아직 전달하지 않은 출력을 수집한다. 소스를 다시 실행하지 않는다. |

`yield_control()` 또는 관찰 시간 만료 시 데몬은 `cell_id`를 반환하고 실행을 계속한다. 셀, 프로세스, 논리 작업은 다른 ID를 쓴다. 결과 수집은 동시에 한 호출만 허용하고 연결이 끊겨도 기존 실행을 새로 시작하지 않는다. 읽기 전용 호출에서는 보존된 결과만 조회할 수 있다.

## 7. 실행 기록, 멱등성, 복구

SQLite 실행 장부가 논리 작업과 하위 호출의 상태를 관리한다. HTTP 요청 ID나 JSON-RPC ID가 재시도 내내 같다고 가정하지 않는다. 연결 이름은 출처로만 기록한다. 다른 연결에서 같은 작업을 찾아도 별도 실행으로 만들지 않는다.

- 기록 항목: `operation_id`, 상위 작업 ID, 연결 ID, 도구명, 정규화한 인자와 실행 경로의 지문, 입력 버전, 상태, 결과 참조, 시작·종료 시각. 비밀 값과 원문 전체는 일반 로그에 남기지 않는다.
- 상태: `received → validated → running → completed | failed | cancelled | uncertain`. 실행 전 거절과 실행 후 결과 불명을 구분한다.
- 논리 ID가 있는 변경 요청은 실행 전에 한 호출만 선점한다. 같은 ID와 같은 입력이면 기존 작업이나 영수증을 반환한다. 입력이 다르면 충돌을 반환한다. 같은 입력에 새 ID를 쓰면 독립 작업이다.
- SQLite 내부 변경과 영수증은 같은 트랜잭션에 저장한다. 파일은 전후 버전으로 대조한다. 셸, 데스크톱 입력, 외부 MCP처럼 결과를 확인할 수 없는 부작용은 `uncertain`으로 두고 자동 재실행하지 않는다.
- 스크립트 중간에 실패해도 완료된 하위 호출을 기록한다. 이전 결과를 복원하려고 JavaScript 전체를 다시 실행하지 않는다. 취소는 이미 발생한 변경을 되돌리지 않는다.

**결정:** `exec`와 `exec_read` 모두 `code` 첫 줄에 `// operation_id: build-42`를 쓸 수 있다. ID는 영문자·숫자·밑줄·마침표·하이픈 1~128자다. ID를 생략하면 호출마다 새 내부 ID를 발급한다. HTTP·JSON-RPC 요청 번호와 연결 ID는 중복 판단에 쓰지 않는다.

- 지문은 진입점, 지시문을 뺀 코드 바이트, 작업 공간의 승인 경로·권한 버전으로 계산한다. 같은 ID를 다른 지문에 쓰면 실행하지 않는다. 경로 권한이 바뀌면 이전 응답도 내보내지 않는다.
- 셀 실행권을 SQLite에 먼저 기록한다. 동시에 같은 요청이 오면 실행 중임을 알린다. 완료·실패 후에는 저장한 첫 응답을 반환한다. 양보한 셀은 첫 응답과 나머지 출력을 구분한다. `tool.read({path: "operation://build-42"})`로 상태와 하위 호출을 조회하고 `operation://build-42/remaining`으로 완료된 나머지 출력의 사본을 확인한다.
- 하위 호출은 부모 ID와 디스패치 순번으로 구분한다. 병렬 호출도 시작 전에 순번을 정한다. 도구 이름과 정규화된 JSON 인자의 지문, 결과 지문을 기록한다. 도중에 멈춘 셀은 `uncertain`으로 남긴다. 파일 변경의 전후 버전이 일치해도 나머지 JavaScript는 실행하지 않는다.

| 상태 | 수명 |
| --- | --- |
| JS 변수, 실행 중인 셀 | 호출 완료·취소 또는 데몬 종료까지 |
| 공유 JSON 저장소 | 데몬 실행 기간 |
| 터미널 | 해당 프로세스의 수명. 데몬 재시작 후 생존을 가정하지 않음 |
| 실행 장부, 설정 | 재시작 후에도 보존 |
| 검색 결과, 출력 파일 | 용량과 보존 기간에 따라 정리. 만료는 재실행 근거가 아님 |
| 터널 키, OAuth 비밀 값 | OS 보안 저장소. 일반 설정에는 참조만 기록 |

## 8. 선택적으로 초기화하는 기능

### Desktop: OMP Computer

[OMP의 Rust Desktop](https://github.com/can1357/oh-my-pi/tree/main/crates/natives/src/desktop)을 참고해 N-API와 Bun 의존 부분을 분리하고 QuickJS에 연결한다. OMP 자체를 상주시키지 않는다. 기존 CUA Driver는 사용하지 않는다.

```javascript
const win = await computer.window({ app: "Finder" });
text(await win.ax());
```

창 목록·핸들, AX 트리와 변경분, 부분 캡처, 클릭·키보드·클립보드, 입력 후 화면 안정화, `computer.run`을 지원 대상으로 삼는다. 창이 닫히거나 관찰이 무효화되면 비슷한 창에 입력하지 않는다. 지원하지 않는 백그라운드 입력을 임의로 전면 입력으로 바꾸지 않는다. OS 권한과 명시적 사용자 승인, 사용자 개입 시 중단을 유지한다. 추가 판단 모델이 필요한 작업은 기본 기능에서 제외한다.

### Browser: Chrome DevTools Protocol

승인된 기존 Chrome, 데몬 전용 프로필, 헤드리스 브라우저를 구분한다. 기존 브라우저 연결은 [Chrome의 사용자 승인 방식](https://developer.chrome.com/docs/devtools/agents/use-cases/auto-connect)을 따른다. 크롬 확장은 설치하지 않는다.

```javascript
// exec: 새 탭을 열고 요소 참조가 있는 요약을 읽는다.
const tab = await browser.open({ url: "https://example.com" });
text(await tab.snapshot());
```

압축한 접근성 트리와 짧은 참조를 제공한다. 이동 시 이전 페이지의 참조를 폐기한다. 빌린 탭은 연결만 해제하고 데몬이 만든 탭과 구분한다. 브라우저 탭 제어와 일반 데스크톱 입력을 서로의 우회 경로로 쓰지 않는다.

### 외부 MCP

`mcp.list()`, `mcp.search({query})`, `mcp.<서버>.<도구>(args)`를 제공한다. stdio와 Streamable HTTP를 지원한다. 캐시된 목록은 서버를 시작하지 않고 조회한다. 최초 호출 시 중복 초기화를 막고 실제 스키마와 권한을 재검증한다. 공유 가능한 연결만 재사용하며 현재 디렉터리에 의존하는 서버는 작업 공간별로 관리한다.

## 9. CLI와 저장 구조

```sh
lmcp init
lmcp start
lmcp status --json
lmcp doctor
lmcp logs
lmcp restart
lmcp stop
lmcp serve
lmcp stdio
```

```sh
printf '%s' "$RUNTIME_KEY_A" | lmcp key add main
printf '%s' "$RUNTIME_KEY_B" | lmcp key add second
lmcp tunnel add openai main --tunnel-id "$TUNNEL_ID_A"
lmcp tunnel add openai second --tunnel-id "$TUNNEL_ID_B"
lmcp tunnel list --json
lmcp tunnel restart main
printf '%s' "$NEW_KEY" | lmcp key rotate second
lmcp oauth configure --origin https://mcp.example.com --listen 127.0.0.1:8765
lmcp restart
lmcp oauth list
lmcp root add "$PWD"
lmcp config set read-only true
```

```sh
lmcp operations --json
lmcp jobs
lmcp jobs show 123
lmcp jobs logs 123
lmcp jobs cancel 123
lmcp terminal list
lmcp computer status
lmcp browser connect headless
lmcp browser disconnect
lmcp mcp list
```

조회 명령은 `--json`을 지원한다. `start`를 반복해도 기존 인스턴스를 재사용한다. `status`는 PID 파일만 읽지 않고 데몬의 실제 응답을 확인한다. `stop`은 확인한 인스턴스만 종료한다. macOS에서 표준 입력으로 받은 키는 Keychain에 저장한다. `--env`는 환경 변수 이름만 등록한다.

기본 데이터 디렉터리는 `~/.local-mcp/`다. 승인 경로와 권한은 `config.toml`, 실행 장부와 계획은 `state.db`, 미리보기 원본은 `artifacts/`, 진단 로그는 `run/daemon.log`에 둔다. 로컬 제어는 `run/control.sock`을 사용한다. 터널·OAuth·외부 MCP의 설정은 각각 `tunnel.db`·`oauth.db`·`external.db`에, 브라우저 연결 설정은 `browser.toml`에 저장한다. 등록 명령은 [README](../README.md)를 참조한다.

```toml
[workspace]
roots = []
read_only = true

[tools]
shell = false
computer = false
browser = false
external = false
semantic = false
```

이 설정은 구조 예시다. 실제 ID와 공개 주소는 등록 과정에서 입력한다. 승인 폴더는 파일 도구에 적용되며 셸과 외부 프로그램 전체를 격리하지 않는다. 셸, 데스크톱 입력, 외부 MCP는 별도 전역 권한으로 관리한다.

## 10. 구현 후보와 성능 목표

| 영역 | 후보와 확인할 점 |
| --- | --- |
| 데몬과 전송 | Rust, Tokio, Axum, rmcp, clap. 이름이 다른 클라이언트에서도 같은 도구 계약을 유지하는지 확인한다. |
| 코드 모드 | rquickjs. 기존 QuickJS의 예외, 양보, 취소, 출력 순서와 자원 한도를 비교한다. |
| 저장과 파일 | rusqlite + WAL, serde, TOML, BLAKE3, grep, ignore, regex, globset. |
| 터미널 | OMP 내장 셸의 독립 재사용 가능성을 조사한다. portable-pty와 tokio::process도 비교한다. |
| 터널 | WebCodex Tunnel과 otunnel을 공식 OpenAI 클라이언트와 비교한다. 시간 제한과 응답 재전송을 특히 확인한다. |
| 데스크톱·브라우저 | OMP 네이티브 계층, chromiumoxide. macOS 권한 귀속과 헬퍼 번들 필요 여부를 확인한다. |

Cargo 워크스페이스는 CLI, 데몬, 전송, MCP, 커널, 런타임, 코딩 도구, Computer, Browser, 저장소를 책임별로 나눈다. 배포 목표는 `lmcp` 바이너리 하나다. 선택한 터널, 브라우저, 외부 MCP, 플랫폼 헬퍼는 별도 프로세스가 필요할 수 있다. 라이선스는 MIT를 우선 검토하며 코드 도입 전에 각 프로젝트의 고지·배포 조건을 확인한다.

| 측정 항목 | 목표치 |
| --- | --- |
| 연결 전 유휴 RSS | 10~20 MB |
| 기본 터널 한 개 연결 후 유휴 RSS | 30 MB 이하 |
| 일반 코딩 작업 RSS | 30~60 MB |
| 로컬 제어 소켓 응답까지 콜드 스타트 | 150 ms 이하 |
| 유휴 CPU | 0.1% 이하 |
| 최초 요청 전 VM·셸·브라우저·외부 MCP | 각각 0개 |

macOS ARM64 릴리스의 로컬 검증에서는 새 데이터 디렉터리에서 실행한 5회의 준비 응답 시점 RSS 중앙값이 9.80 MiB(9.80~9.86), 시작 시간은 5.54 ms(5.37~25.16)였다. 로컬 제어 서버에 터널 1개를 연결하고 실제 초기화·목록 조회 후 측정한 5회의 RSS 중앙값은 14.61 MiB(14.56~14.75)였다. 터널 2개에서 상태를 공유한 직후에는 자식 프로세스 없이 17.06 MiB를 관측했다(1회). 인터넷 연결·제공자 로그인·실제 공개 터널의 비용은 포함하지 않는다. 다른 장비의 성능 보장값이 아니다.

## 11. 구현 순서와 완료 조건

1. **동작 기준 수집.** 기존 WGPT를 참조 구현으로 삼는다. `rust-anything`으로 이전 가능한 단위를 분석하고 관찰 가능한 결과·오류·파일 변경을 기록한다. 의도한 이름 변경과 동작 차이를 구분한다.
2. **데몬과 CLI.** 중복 시작, 정확한 인스턴스 종료, 데이터 디렉터리 소유권, 인증된 로컬 제어를 검증한다.
3. **MCP와 QuickJS.** 실제 `tools/list`에 두 도구만 나오는지, 양보 후에도 읽기 전용 제한과 출력 순서가 유지되는지 확인한다.
4. **읽기와 검색.** 다중 범위, 긴 줄, UTF-8, 이미지, 검색 커서 만료와 권한 변경을 검증한다.
5. **편집.** 두 문법으로 같은 변경을 만들고 중복 일치, 겹치는 치환, 다중 파일 부분 실패와 동시 외부 수정을 확인한다.
6. **셸과 프로세스.** PTY 입력, 일반 파이프, 비정상 종료 코드, 장기 작업, 미수집 출력과 재조회 결과를 대조한다.
7. **실행 장부와 복구.** 같은 ID의 동시 요청, 다른 ID의 같은 입력, 변경 직후 연결 단절, 강제 종료를 구분해 실제 부작용 횟수를 확인한다.
8. **OpenAI 다중 터널.** 두 계정에서 같은 작업을 조회하고 한 터널의 재연결과 키 교체 중에도 다른 작업이 유지되는지 확인한다.
9. **Gemini와 stdio.** 실제 맞춤 앱의 등록·승인·해지, 무상태 재연결, 로컬 클라이언트와의 작업 공유를 확인한다.
10. **외부 MCP.** 목록 조회만으로 프로세스가 생기지 않는지, 첫 동시 호출이 중복 시작하지 않는지 검증한다.
11. **Computer.** 네이티브 계층을 분리하고 실제 권한 주체, 창 참조 무효화, 입력 후 관찰과 사용자 중단을 검증한다.
12. **Browser.** 기존·전용·헤드리스 모드, 페이지 변경, 빌린 탭 보존을 확인한다.
13. **최적화.** 선택적 의미 검색과 출력 저장 비용을 측정하고 정확도와 성능을 함께 비교한다.
14. **배포 전 검증.** 합의한 동작 차이 외에 미해결 불일치가 없는지 확인하고 실제 ChatGPT와 Gemini에서 같은 작업을 인계한다. 기존 서비스 종료나 운영 전환은 별도 결정이다.

## 12. 제외 범위와 참고 자료

Electron GUI와 트레이, Chrome 확장, 대화 녹화·복구, 모델 프록시, 자체 추론 서버, 계정별 사용자 격리, Hashline, 기존 CUA Driver는 포함하지 않는다. Node.js나 Bun을 기본 데몬의 실행 조건으로 두지 않는다.

- [OMP](https://github.com/can1357/oh-my-pi): 도구 명칭, Eval, 네이티브 실행과 Computer
- [Rel.AI](https://github.com/Kyne0328/rel-ai-chatgpt-web-harness), [Gemination](https://github.com/remorser58/gemination/blob/HEAD/docs/architecture.md): 다중 연결과 Gemini 인증
- [OpenAI tunnel-client](https://github.com/openai/tunnel-client), [WebCodex Tunnel](https://github.com/yyjeqhc/webcodex/tree/HEAD/crates/webcodex-openai-tunnel), [otunnel](https://github.com/zetaloop/otunnel): 터널 프로토콜과 내장 후보
- [codex-free](https://github.com/hypnguyen1209/codex-free), [OpenAI Codex](https://github.com/openai/codex): Rust MCP와 패치·터미널 동작
- [MCPtoCodeMode](https://github.com/minkaworks/mcptocodemode), [rmcp-codemode](https://github.com/G36maid/rmcp-codemode): QuickJS, 도구 탐색과 실행 예산
- [agent-browser](https://github.com/vercel-labs/agent-browser), [chromiumoxide](https://github.com/mattsse/chromiumoxide): 브라우저 제어와 요소 참조
- [jcode](https://github.com/1jehuang/jcode), [MCP Agent Mail Rust](https://github.com/Dicklesworthstone/mcp_agent_mail_rust): 외부 MCP 공유와 멱등성

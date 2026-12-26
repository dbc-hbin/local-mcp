# Local MCP

Local MCP는 Apple Silicon Mac에서 실행하는 1인용 Rust MCP 서버다. 한 클라이언트에서 빌드를 시작하고 다른 클라이언트에서 같은 작업 ID로 로그를 읽거나 터미널에 입력할 수 있다. 클라이언트를 닫아도 데몬과 작업은 계속 실행된다.

[빠른 시작](#빠른-시작) · [파일과 검색](#파일-도구-시작하기) · [작업 복구](#연결을-끊은-뒤-같은-요청-이어받기) · [브라우저와 Mac 제어](#chrome과-macos-computer) · [설계와 검증 기준](docs/design.md)

| 연결할 곳 | 연결 방식 | 필요한 설정 |
| --- | --- | --- |
| 로컬 MCP 클라이언트 | `lmcp stdio` | 실행 중인 데몬과 바이너리의 절대 경로 |
| [ChatGPT](#chatgpt-여러-openai-터널) | OpenAI Secure MCP Tunnel | 터널별 ID와 런타임 키 |
| [Gemini](#gemini-https와-oauth) | Streamable HTTP와 OAuth | 공개 HTTPS 주소와 로컬 승인 |

**모든 연결은 같은 폴더와 권한을 공유한다.** 서로 신뢰하지 않는 사용자에게 한 데몬을 공유하지 않는다. 처음에는 파일 접근 폴더가 없고 셸, 브라우저, Mac 제어와 외부 MCP는 꺼져 있다.

## 빠른 시작

### 1. Mac에서 데몬 시작하기

Rust 1.89 이상, Xcode 명령줄 도구와 macOS SDK, SQLite 3.38 이상과 개발 헤더가 필요하다. Node.js나 별도 터널 키는 로컬 실행에 필요 없다. 저장소 루트에서 다음 명령을 실행한다.

```sh
cargo build --locked -p lmcp
export PATH="$PWD/target/debug:$PATH"
lmcp start
lmcp status --json
command -v lmcp
```

상태 응답에서 데몬의 `instance_id`와 `pid`를 확인한다. 마지막 줄에 출력된 실행 파일의 절대 경로를 다음 단계에 사용한다. 위 PATH 설정은 현재 터미널에만 적용된다.

### 2. MCP 클라이언트에 등록하기

`mcpServers` 형식을 쓰는 클라이언트에서는 `command`를 앞서 확인한 경로로 바꾼다. 다른 형식에서도 실행 파일은 같고 인자는 `stdio` 하나다.

```json
{
  "mcpServers": {
    "local-mcp": {
      "command": "/absolute/path/to/local-mcp/target/debug/lmcp",
      "args": ["stdio"]
    }
  }
}
```

### 3. 연결 확인하기

클라이언트에 읽기 전용 도구 `exec_read`와 변경 가능한 도구 `exec`가 보이면 `exec_read`에 다음 인자를 보낸다. 폴더 접근 권한 없이도 결과에 `42`가 표시된다.

```json
{"code":"text(6 * 7)"}
```

이제 [작업 폴더를 읽기 전용으로 등록](#파일-도구-시작하기)하거나 아래 예제로 두 클라이언트 사이에서 값을 공유할 수 있다. 데몬에 연결할 수 없다면 `lmcp status --json`으로 실행 여부를 확인한다. 데몬과 클라이언트에서 같은 데이터 디렉터리를 지정해야 한다.

## 데몬 관리

- `lmcp init`은 개인 데이터 디렉터리만 준비한다. `start`도 디렉터리가 없으면 생성한다.
- `lmcp serve`는 포그라운드 실행, `restart`는 교체, `stop`은 현재 연결한 인스턴스 종료다. 종료하면 셀과 저장 값이 사라진다.
- 기본 경로는 `~/.local-mcp`다. 별도 경로에서는 모든 명령에 같은 `--data-dir <절대경로>`를 넘긴다. 디렉터리와 `run/`은 실행 사용자만 접근할 수 있어야 한다. 백그라운드 진단은 `run/daemon.log`에 기록한다.
- Unix 소켓 양쪽에서 운영체제의 사용자 ID를 확인한다. 같은 OS 사용자의 다른 프로세스도 접근할 수 있다. 네트워크에 공개하는 인증 방식이 아니다.

## MCP 도구

`exec`와 `exec_read`는 `code` 문자열 하나를 받는다. 아래 두 호출은 다른 클라이언트에서 실행해도 된다.

```javascript
// exec
store("build", { step: 2 });
text(await Promise.all([1, 2]));
```

```javascript
// exec_read
text(load("build").step);
```

셀마다 새 VM을 사용한다. 프로그램은 `text`, `image`, `audio`, `generatedImage`, `notify`로 출력을 지정한다. `searchTools(query)`, `describeTool(name)`, `describeNamespace(name)`으로 사용법을 확인한다.

### 오래 걸리는 작업의 결과 받기

`exec`와 `exec_read`는 2.25초가 지나거나 `yield_control()`을 호출하면 그때까지의 출력과 `cell_id`를 반환한다. 검색, 문서 처리, 브라우저, Mac 제어, 외부 MCP 호출과 그 뒤의 코드가 같은 VM에서 계속 실행된다. 명령을 다시 보낼 필요가 없다.

- stdio는 완료 시 `notifications/local-mcp/cell_completed`를 보낸다. 다음 성공한 도구 응답에도 `cell_completions`가 한 번 붙는다. ChatGPT 터널에서는 다음 호출이 필요하다. 전달 범위와 전송 실패 처리는 [셸 작업](#셸과-백그라운드-작업)과 같다. 중복 여부는 `cell_id`로 판단한다.
- `status`는 `running`, `completed` 또는 `failed`다. 완료 알림은 남은 텍스트 출력의 첫 8 KiB 또는 오류를 담는다. 생략한 내용이나 미디어가 있으면 `truncated: true`와 원본 경로를 확인한다.
- `text(await tool.read({path: "cell://" + cell_id}))`로 상태와 남은 출력 전체를 여러 번 읽을 수 있다. `exec`에서는 `text(await wait(cell_id))`로 한 번 수집할 수도 있다. 한 번에 최대 2초 기다린다. 자동 알림과 조회는 이 수집 기회를 소비하지 않는다. `exec_read`는 인계 후에도 `store`와 `wait`를 호출할 수 없다.
- 실행 중에는 만료되지 않는다. 완료한 셀의 원본은 완료 시점부터 5분간 보관한다. 자동 알림이나 `wait` 수집 뒤에도 같은 기한까지 `cell://`로 다시 읽을 수 있다. 최근 256건 또는 출력 합계 128 MiB를 넘으면 먼저 완료한 결과부터 지운다. 미전달 알림은 응답 한 번에 8건씩 보낸다.
- 작업 권한이 바뀌면 이전 결과에 접근할 수 없다. 데몬을 재시작하거나 보관 기한이 지난 뒤에도 결과가 필요하면 [실행 전에 작업 ID를 지정한다](#연결을-끊은-뒤-같은-요청-이어받기).

동시 셀은 4개다. 셀마다 JavaScript 실행은 3초, 도구와 타이머 대기를 포함한 전체 실행은 300초로 제한한다. 개별 도구의 제한은 별도로 적용한다. VM 힙은 64 MiB, 명시적 출력은 32건·총 16 MiB까지다. 공유 저장소는 데몬 수명 동안 최대 256개 키와 총 8 MiB를 보관한다. 공유 저장 값은 재시작하면 사라지며, 저장한 실행 영수증은 유지된다.

## 연결을 끊은 뒤 같은 요청 이어받기

한 번만 실행할 변경에는 `code` 첫 줄에 `// operation_id: ID`를 넣는다. ID에는 영문자, 숫자, 마침표, 밑줄과 하이픈을 1~128자 쓸 수 있다. ID를 생략하면 같은 코드도 호출할 때마다 새로 실행한다.

```javascript
// operation_id: update-title-01
text(await tool.edit({ path: "notes.txt", oldText: "draft", newText: "ready" }));
```

응답을 받지 못했다면 같은 도구에 같은 코드를 다시 보낸다. 실행 중이면 상태를 알려 주고, 끝났으면 저장한 성공 또는 실패 응답을 돌려준다. 코드를 바꾸거나 권한이 달라진 뒤 같은 ID를 쓰면 충돌로 거절한다. **새 ID를 쓰면 독립 실행이므로 상태를 먼저 확인한다.**

```javascript
// exec_read: 완료된 하위 호출과 실행 중인 호출을 확인한다.
text(await tool.read({ path: "operation://update-title-01" }));
```

- `lmcp operations --json`은 최근 100건, `lmcp operations update-title-01 --json`은 해당 작업과 하위 호출을 보여 준다. 로컬 CLI에서는 데몬을 꺼도 조회할 수 있다.
- `yield_control()`을 쓴 작업은 첫 응답의 `cell_id`까지 그대로 반환한다. 셀이 만료되거나 데몬을 재시작하면 이전 `cell_id`로 대기할 수 없다. 완료된 나머지 출력은 `tool.read({path:"operation://ID/remaining"})`으로 소비하지 않고 읽을 수 있다.
- 도중에 데몬이 강제 종료되면 다음 시작 때 끝나지 않은 셀을 `uncertain`으로 표시한다. 파일은 변경 계획과 현재 내용을 대조한다. 셸 등 결과를 확인할 수 없는 호출은 재실행하지 않는다. 이미 발생한 변경을 자동으로 되돌리지 않는다.
- `state.db`에는 ID와 하위 호출 기록, 명시한 ID의 응답이 저장된다. 코드와 인자는 지문만 남기지만 **응답에 출력한 값은 그대로 저장되므로 비밀을 출력하지 않는다.** 응답은 최대 7일, 직렬화된 응답 총 128 MiB까지 유지한다. 응답이 만료돼도 같은 ID를 다시 실행하지 않는다. ID 없이 완료한 호출의 기록은 최근 256건만 남긴다.

## 파일 도구 시작하기

처음에는 승인 폴더가 없다. 데몬을 실행한 OS 사용자만 신뢰하는 환경에서 사용한다. 승인 폴더는 모든 로컬 클라이언트가 공유하고, 기본값으로 `exec`에 파일 변경을 허용하므로 조회만 필요하다면 폴더를 추가하기 **전에** 읽기 전용으로 설정한다.

```sh
lmcp config set read-only true
lmcp root add "$PWD"
lmcp root list --json
lmcp config get --json
```

절대 경로로 승인한 첫 번째 폴더가 상대 경로의 기준이다. 나머지는 목록에 나온 절대 경로로 접근한다. 데몬 전용 데이터와 작업 폴더는 겹치면 안 된다. 상위 경로(`..`)와 작업 폴더 안의 심볼릭 링크는 거절한다. 설정은 데이터 폴더의 `config.toml`에 저장되고 다음 파일 호출부터 적용된다.

모든 연결에 현재 사용자의 파일 접근 범위를 허용하려면 `lmcp config set all-files true`를 실행한다. 기본값은 꺼짐이다. 켜면 승인 폴더 밖의 절대 경로도 사용할 수 있다. 승인 폴더가 없으면 상대 경로와 셸의 시작 위치는 홈 폴더 기준이다. 파일 도구는 데몬 전용 데이터 폴더를 제외한다. 심볼릭 링크 제한, 읽기 전용 설정과 macOS 권한은 그대로 적용된다. `lmcp config set all-files false`로 기존 승인 폴더만 허용하는 모드로 돌아간다. 셸과 외부 프로그램은 이 파일 제한으로 격리되지 않는다.

두 MCP 도구에서 다음처럼 호출한다. 파일 도구는 결과를 사용할 때까지 `await`한다.

```javascript
const [head, files] = await Promise.all([
  tool.read({ path: "README.md:1-5" }),
  tool.glob({ path: "crates/**/*.rs", limit: 10 })
]);
text(head);
text(files);
const page = await tool.grep({ path: "crates", pattern: "struct Engine", limit: 5 });
text(page.hits);
if (page.next_cursor) text(await tool.grep({ cursor: page.next_cursor }));
```

- `read`는 UTF-8 텍스트 또는 정렬된 한 단계 폴더 목록을 반환한다. `:N`, `:N-M`, `:N-`, `:-N`, `:N+개수`, `:1-3,7-8`, `:raw`를 지원한다. 실제 동명 파일을 우선하며 선택한 줄은 파일 순서로 한 번씩 반환한다. 텍스트 출력은 512 KiB 이하다.
- PNG, JPEG, GIF, WebP는 `image(await tool.read({path: "photo.png"}))`로 출력한다. 입력은 최대 8 MiB이며 디코딩 한도가 적용된다.
- `grep`은 대소문자를 구분하는 정규식 검색이 기본이다. `case: false`로 대소문자를 무시하고 `literal: true`로 고정 문자열을 찾는다. 정규식 문법이 틀리면 고정 문자열로 검색하고 `scan.warning`에 알린다. `skip`은 일치한 **파일** 수만큼 건너뛴다.
- `glob`과 `grep`은 경로를 생략하면 작업 폴더를 검색한다. `path: "src;tests;!**/*.tmp"`처럼 여러 경로와 제외 패턴을 지정할 수 있다. 여러 경로 중 없는 경로는 `scan.missing`에 표시한다. `*.rs`는 하위 폴더도 검색한다. `.gitignore`를 무시하려면 `gitignore: false`를 쓴다. `.git`과 데몬 데이터는 계속 제외한다. `glob`은 기본으로 숨김 파일을 포함하며 `hidden: false`로 제외한다.
- 두 도구는 `hits`, `next_cursor`, `truncated`, `scan`을 반환한다. 기본 50건, 최대 500건씩 조회한다. 다음 페이지에는 같은 도구에 `cursor`와 선택적 `limit`만 전달한다. 커서는 최초 결과를 가리키며 15분 경과, 최근 8개 스냅샷에서 밀려난 경우, 승인 설정 변경 시 만료된다.

파일 변경이 필요하면 `lmcp config set read-only false`로 허용한 뒤 **`exec`에서만** 실행한다. 아래 예시는 작업 폴더에 파일을 만들거나 덮어쓴다.

```javascript
await tool.write({ path: "sample.txt", content: "one\ntwo\n" });
await tool.edit({ path: "sample.txt", oldText: "one", newText: "first" });
text(await tool.apply_patch({
  input: "*** Begin Patch\n*** Update File: sample.txt\n@@\n-two\n+second\n*** End Patch"
}));
```

`edit`는 일치 지점이 하나여야 한다. 여러 곳을 바꾸려면 `replaceAll: true`로 지정한다. `edits: [{oldText, newText}, …]`는 원본 기준으로 검사하고 중복·겹침은 거절한다. `apply_patch`는 추가, 삭제, 수정, 수정과 이동을 지원한다. 한 패치에서 같은 대상을 중복 지정할 수 없다. 세 도구는 `changed` 경로 목록을 반환한다. 여러 파일을 쓰다 실패하면 이미 쓴 파일을 다시 확인해 복구하고, 외부 변경과 충돌한 경로는 덮어쓰지 않는다. 전원 손실이나 강제 종료까지 되돌리는 영속 트랜잭션은 아니다.

`lmcp root remove <승인한 절대경로>`로 접근을 철회한다. 이미 모델에 전달한 내용이나 공유 JSON 저장소의 사본까지 지워지지는 않는다.

## 셸과 백그라운드 작업

**셸은 기본적으로 꺼져 있다.** 승인 폴더는 명령의 시작 위치만 제한한다. 명령은 데몬 사용자 권한으로 실행되므로 폴더 밖에도 접근할 수 있다. 로컬 클라이언트를 모두 신뢰할 때만 다음 명령으로 허용한다. 변경은 다음 호출부터 적용된다.

```sh
lmcp config set read-only false
lmcp config set shell true
```

`exec`에서 `tool.bash`를 호출한다. 각 호출은 새 Bash를 시작한다. `workdir`을 생략하면 첫 번째 승인 폴더를 쓴다. 셸 프로필을 읽지 않으며 PATH, HOME, 사용자와 언어 등 기본 환경만 전달한다.

```javascript
// exec: 명령의 stdout과 stderr를 순서대로 합쳐서 받는다.
text(await tool.bash({ command: "printf 'ready\n'; exit 7", workdir: "." }));
```

`background: true` 또는 끝의 `&`는 작업을 시작하고 바로 ID를 돌려준다. `pty: true`는 실제 터미널을 할당한다. 작업이 살아 있는 동안 같은 ID로 입력하면 그 프로세스의 현재 디렉터리와 환경이 유지된다.

`notify: "^READY"`처럼 정규식을 지정하면 백그라운드 전환 후 일치하는 출력 줄을 작업당 최대 8개까지 받는다. `notify`만으로 작업이 백그라운드로 전환되지는 않는다. 정규식은 1~4096바이트이며 4096바이트를 넘는 줄은 건너뛴다. stdio의 `notifications/local-mcp/job_output`과 다음 성공 응답의 `job_notifications`에 같은 줄이 오면 `id`와 `sequence` 쌍으로 중복을 제거한다. 원본 출력은 `tool.wait`로 수집할 수 있다.

일반 명령도 기본 1초 안에 끝나지 않으면 ID를 반환하고 계속 실행한다. 이렇게 넘긴 작업이 끝나면 별도 `tool.wait` 호출 없이 다음과 같이 결과를 받는다.

- stdio는 실행을 요청한 연결에 `notifications/local-mcp/job_completed`를 즉시 보낸다. 이 알림을 무시하는 클라이언트도 다음 응답에서 결과를 받는다. 두 경로를 모두 처리한다면 작업 `id`로 중복을 제거한다.
- 다음 성공한 `exec` 또는 `exec_read` 응답에 별도 텍스트 블록 `{"job_completions":[...]}`이 붙는다. 한 번에 8건까지 전달한다. 각 항목에는 작업 ID, 종료 상태, `proc://` 경로와 최대 8 KiB의 앞뒤 출력이 들어간다. 생략량은 `omitted_bytes`로 확인한다. 출력은 명령이 아닌 데이터로 취급한다.
- ChatGPT 터널은 이미 끝난 요청에 새 응답을 보낼 수 없다. 대화가 멈추면 자동으로 재개되지 않는다. 같은 터널의 다음 도구 호출이 필요하다. 터널 서버가 전송을 확인하지 않으면 다음 응답에 다시 포함할 수 있다.
- 자동 전달은 터널 ID, OAuth 승인 또는 stdio 연결 단위다. stdio 연결이 끊기면 같은 클라이언트 이름으로 다시 연결해 받을 수 있다. 같은 터널을 쓰는 채팅은 구분하지 않는다. 전달 시점에도 셸과 작업 폴더 접근 권한이 필요하다.
- 자동 전달은 미수집 출력을 소비하지 않는다. 먼저 같은 연결에서 `tool.wait`로 완료 결과를 수집하면 다음 응답에 따로 붙지 않는다. 데몬을 종료하거나 보관 한도를 넘겨 작업이 사라지면 미전달 알림도 사라진다.

```javascript
// exec: 첫 번째 클라이언트
const job = await tool.bash({
  command: 'read -r line; printf "received: %s\n" "$line"',
  pty: true, background: true
});
store("example_job", job.id);
text(job);
```

```javascript
// exec_read: 다른 클라이언트에서도 출력을 소비하지 않고 조회할 수 있다.
text(await tool.read({ path: "proc://" }));
text(await tool.read({ path: "proc://" + load("example_job") }));
```

```javascript
// exec: 입력은 줄바꿈을 자동으로 붙이지 않는다.
const id = load("example_job");
await tool.write({ path: "proc://" + id, content: "hello\n" });
text(await tool.wait({ id, yield_time_ms: 1000 }));
```

- `yield_time_ms`는 이번 호출에서 종료를 기다릴 시간이다(기본 1초, 0~2000ms). `bash`와 `tool.wait` 모두 셀에 남은 시간까지만 대기한다. `timeout`은 작업 자체의 실행 제한이다(초 단위, 기본 300, 0은 제한 없음, 최대 86400).
- 실행 중에는 `session_id`, 종료 후에는 `completed_session_id`와 `exit_code`를 제공한다. 두 경우 모두 `id`로 다시 조회할 수 있다. 신호로 종료되면 `signal`을 확인한다. 작업 ID는 운영체제 PID가 아니다.
- `tool.wait({id})`는 아직 수집하지 않은 출력을 반환한다. 완료분을 수집한 뒤 다시 요청하면 `output_replayed: true`로 보관 출력을 반환한다. 명령을 다시 실행하지 않는다. 전역 `wait(cell_id)`는 별도로 JavaScript 셀을 수집한다.
- 표준 입력은 호출당 UTF-8 64 KiB까지 그대로 보낸다. 빈 문자열만 보내면 아무것도 쓰지 않는다. 일반 파이프는 `eof: true`를 함께 보내 입력을 닫을 수 있다. PTY에서는 터미널의 제어 문자를 사용한다. 완료된 작업에는 입력할 수 없다.
- 중단 요청은 `tool.write({path: "proc://" + id + "/kill", content: ""})`다. `stopping`은 종료 확인이 아니다. 데몬은 종료 시에도 살아 있는 작업의 프로세스 그룹을 중단한다. 새 세션을 만들어 독립한 프로그램은 이 범위에 포함되지 않는다.
- 실행 중인 작업은 최대 64개다. 최근 완료된 256개는 데몬 종료까지 보관한다. 미수집 출력은 최대 1 MiB, 조회용 기록은 최대 256 KiB다. 초과하면 앞뒤를 보존하고 `omitted_bytes`를 보고한다.

`lmcp config set shell false`는 새 셸 호출과 기존 작업의 MCP 접근을 차단하지만 실행 중인 작업을 종료하지는 않는다. 로컬 CLI는 별도로 작업을 확인하고 중단할 수 있다. 아래 숫자는 실제 `lmcp jobs`에 나온 ID로 바꾼다.

```sh
lmcp jobs --json
lmcp jobs show 123
lmcp jobs logs 123
lmcp jobs cancel 123
lmcp terminal list
lmcp terminal stop 123
```

## ChatGPT: 여러 OpenAI 터널

OpenAI에서 발급한 **서로 다른 터널 ID와 런타임 키**를 준비한다. OpenAI 쪽에서도 이용할 계정만 연결할 수 있도록 제한한다. 각 터널은 같은 폴더와 권한을 공유한다. 관리자 키는 등록할 수 없다. 기존 WGPT가 사용하는 터널을 동시에 실행하지 않는다.

`lmcp tunnel setup --gui`로 macOS 설정 창을 연다. 등록한 터널의 로컬 이름, 터널 ID, 연결 상태가 표시된다. OpenAI 터널은 ChatGPT 로그인 이메일을 제공하지 않는다. **Refresh**로 상태를 다시 읽는다.

- **Add Tunnel…**을 누르면 등록 창이 열린다. 등록한 터널이 없으면 이 창부터 열린다. 로컬 이름, 터널 ID, 런타임 API 키를 입력하고 **Save and Enable**을 누르면 키를 Keychain에 저장하고 터널을 등록한다. 데몬이 실행 중이면 즉시 연결을 시작한다.
- **Disconnect…**를 누르고 이름과 터널 ID를 확인한 뒤 **Disconnect**를 누르면 이 Mac의 해당 터널 등록만 해제한다. 저장한 키와 OpenAI 쪽 터널은 남는다. 다시 연결하려면 `lmcp tunnel add openai main --tunnel-id "$TUNNEL_ID_A"`처럼 기존 키 이름을 사용한다. 로컬 이름과 키 이름이 다르면 `--key 키이름`을 지정한다.

`changes saved, but the running daemon could not be notified`가 표시되면 로컬 설정은 바뀌었지만 데몬에 즉시 반영됐는지는 알 수 없다. 등록을 반복하지 말고 `lmcp tunnel list --json`으로 확인한다. 제어 소켓이 복구된 뒤에도 반영되지 않으면 실행 중인 작업을 마치고 `lmcp restart`를 실행한다. 해제된 터널의 워커는 다음 폴링 응답을 처리하기 전에 멈춘다. 이미 실행 중인 작업은 취소되지 않는다.

터미널에서는 `lmcp tunnel setup`으로 같은 정보를 입력한다. 키는 화면에 표시되지 않는다. 마지막 질문에 `y`로 답하면 등록한다. Enter를 누르면 취소된다.

키를 환경 변수로 관리한다면 `lmcp tunnel setup --env RUNTIME_KEY_A`를 쓴다. 설정할 때와 데몬을 시작할 때 모두 해당 변수가 필요하다. `lmcp tunnel list --json`에서 연결 상태를 확인한다.

대화형 설정 대신 키와 터널을 따로 등록할 수도 있다.

```sh
# macOS: 키를 명령행에 적지 않고 표준 입력으로 Keychain에 전달한다.
printf '%s' "$RUNTIME_KEY_A" | lmcp key add main
printf '%s' "$RUNTIME_KEY_B" | lmcp key add second
lmcp tunnel add openai main --tunnel-id "$TUNNEL_ID_A"
lmcp tunnel add openai second --tunnel-id "$TUNNEL_ID_B"
lmcp start
lmcp tunnel list --json
```

- Keychain 대신 `lmcp key add main --env RUNTIME_KEY_A`를 쓰면 변수 이름만 저장한다. 변수는 데몬 시작 시 환경에 있어야 한다. 이미 실행 중인 데몬은 다른 셸에서 바꾼 환경 값을 볼 수 없다.
- 등록과 변경은 실행 중에도 반영된다. `printf '%s' "$NEW_KEY" | lmcp key rotate main`은 해당 키를 사용하는 연결만 교체한다. `lmcp tunnel restart main`은 해당 연결만 재시작한다. `lmcp tunnel remove main` 후 `lmcp key remove main`으로 로컬 설정을 지운다. 제공자 측 터널과 키는 별도로 관리한다.
- `ready`는 제어 서버에서 폴링에 성공했다는 뜻이다. 실제 도구 실행이 완료되어야 `last_successful_call`이 기록된다. `authorization_required`는 제공자 권한이나 키를 확인해야 한다는 뜻이다.
- [OpenAI 공식 큐 프로토콜](https://github.com/openai/tunnel-client/blob/main/docs/protocol.md)을 Rust에서 직접 처리한다. 별도 `tunnel-client` 프로세스나 수신 포트가 없다. 네트워크 오류로 응답을 다시 보낼 때 명령을 재호출하지 않는다. 재시도할 변경에는 `operation_id`도 지정한다.

## Gemini: HTTPS와 OAuth

고정 HTTPS 주소에서 루프백으로 전달하는 역방향 프록시와 공개 도메인이 필요하다. TLS는 프록시에서 종료하고 공개 `Host`를 보존한다. 프록시는 `/mcp`, `/.well-known/*`, `/register`, `/authorize`, `/continue`, `/consent.css`, `/token`을 전달해야 한다. 제어 소켓은 공개하지 않는다.

```sh
lmcp oauth configure --origin https://mcp.example.com --listen 127.0.0.1:8765
lmcp restart
lmcp oauth list --json
```

1. 예시 도메인을 소유한 역방향 프록시의 실제 주소로 바꾼다. [Gemini 맞춤 앱](https://support.google.com/gemini/answer/17209137)에는 `https://mcp.example.com/mcp`를 등록한다.
2. 직접 시작한 브라우저 화면과 `lmcp oauth list`의 요청 ID·리디렉션 URI를 대조한다. 앱 이름은 검증되지 않은 값이다. `lmcp oauth approve ID` 또는 `lmcp oauth reject ID` 후 원래 화면에서 Continue를 누른다.
3. `lmcp oauth revoke CLIENT_ID`는 해당 클라이언트의 승인을 철회한다. `lmcp oauth disable`은 전체 등록을 철회한다. 리스너를 닫으려면 재시작한다.

동적 등록은 공개 클라이언트(`none`), 권한 코드는 PKCE S256, `resource`는 등록한 전체 `/mcp` URL이다. 액세스는 최대 1시간, 갱신은 최대 30일이다. 이미 교체한 갱신 토큰을 재사용하면 해당 승인도 해지된다. `--allow-loopback-http`는 동일한 로컬 수신 주소에서만 검증용으로 허용한다. 실제 제공자 연결은 별도 계정 등록과 승인이 필요하다.

## ChatGPT와 Gemini의 작업 인계 확인

먼저 위의 두 연결을 승인한다. 빈 작업 공간에서 시작해도 된다. 셸·브라우저·Computer·외부 MCP는 모두 꺼 둔다. 이 검사는 공유 메모리에만 값을 쓰므로 **전역 읽기 전용으로 잠가 둔 운영 데몬에서는 실행하지 않는다.** 같은 데몬에서 재시작 없이 순서대로 실행한다. 매 검사마다 아래 `check-17`을 새 이름으로 모두 바꾼다. 비밀 값은 넣지 않는다.

1. ChatGPT의 Local MCP `exec`에서 다음 코드를 그대로 실행한다.

```javascript
// operation_id: check-17-send
const marker = Math.random().toString(36).slice(2);
store("sent", marker, "check-17");
text(marker);
```

2. 확인값을 알려 주지 않고 Gemini의 Local MCP `exec`에서 다음 코드를 실행한다. 출력이 첫 번째 값과 같아야 한다.

```javascript
// operation_id: check-17-receive
const marker = load("sent", "check-17");
if (!marker) throw Error("No handoff");
store("reply", marker + ":received", "check-17");
text(marker);
```

3. ChatGPT의 Local MCP `exec_read`에서 응답을 읽는다. 두 번째 ChatGPT 계정이 있다면 그쪽에서 실행한다. 첫 값 뒤에 `:received`가 붙어 있어야 한다.

```javascript
// operation_id: check-17-return
text(load("reply", "check-17"));
```

4. Mac에서 아래 명령으로 세 실행의 `status`가 모두 `completed`인지 확인한다. `connection`은 순서대로 `openai:…`, `gemini`, `openai:…`여야 한다. 이 값은 접속 경로를 뜻하며 로그인 계정의 신원을 보증하지 않는다.

```sh
lmcp operations check-17-send --json
lmcp operations check-17-receive --json
lmcp operations check-17-return --json
```

## 선택 도구

셸·외부 MCP·브라우저·Computer·의미 검색은 기본적으로 꺼져 있다. 모든 연결이 같은 권한을 사용하므로 신뢰할 수 있는 클라이언트만 등록한다. `lmcp config get --json`으로 현재 값을 확인하고 `lmcp config set 기능 false`로 새 호출을 차단한다. 이미 시작한 작업을 취소하려면 별도 중단이 필요하다.

### 외부 MCP

```sh
lmcp mcp add-stdio local --cwd "$PWD" -- /absolute/path/to/program arg
lmcp mcp add-http remote https://mcp.example.com/service
lmcp config set external true
lmcp mcp list
```

`--data-dir`와 `--json` 같은 전역 옵션은 `--`보다 앞에 둔다. `--` 뒤의 모든 인자는 외부 프로그램에 전달되고 설정 DB에 저장된다. 비밀 값을 넣지 않는다. `mcp.list()`, `mcp.search({query})`, `mcp.describe({server,tool})`는 캐시만 읽는다. `exec`에서 `await mcp.refresh({server:"local"})`로 도구를 확인하고 `text(await mcp.local.echo({value:"hello"}))`처럼 호출한다. 스키마가 바뀌면 다시 확인한다. `lmcp mcp remove local`로 등록을 지운다.

### Chrome과 macOS Computer

```sh
lmcp browser connect headless
lmcp config set browser true
lmcp computer status
lmcp config set computer true
```

Chrome 확장은 필요 없다. `headed`는 별도의 일반 창을 사용하고 `headless`는 화면 없이 실행한다. 기존 Chrome에는 사용자가 이미 승인한 로컬 CDP 주소로만 `lmcp browser connect existing --endpoint http://127.0.0.1:9222`를 실행한다. `browser.tabs()`의 정확한 `target`을 지정해 빌린 탭은 `close()`가 분리만 한다. `lmcp browser disconnect`는 다음 호출에 적용된다. 개인 프로필과 로그인 상태를 복사하지 않는다.

```javascript
// exec
const tab = await browser.open({url:"about:blank"});
text(await tab.snapshot());
await tab.close();
```

Computer는 macOS 접근성·화면 기록 권한을 자동으로 요청하지 않는다. `computer.window({app:"Finder"})`는 한 개의 열린 창만 선택한다. `win.ax()`, `win.axDelta()`, `image(await win.screenshot())`, `win.zoom({x,y,width,height})`로 확인하고 `win.ref(ref).press()` 등으로 조작한다. 입력 후에는 다시 관찰한다. 포커스 변경, 만료된 참조 또는 사용자 개입 시 중지하고 상태를 확인한다. `computer.run(async ({desktop}) => …)` 안에서도 원래 진입점의 권한이 적용된다.

창이 다른 앱 뒤에 있어도 `win.type("검증")`, `win.press("enter")`, `win.click(x, y)`을 사용할 수 있다. 키 입력은 대상 앱 안에서 어느 창이 키를 받는지 확인한 뒤 보낸다. 클릭 좌표는 직전에 찍은 전체 창 스크린샷의 픽셀 기준이다. 다른 창으로 입력이 갈 수 있거나 macOS에서 창을 지정할 수 없으면 `BackgroundUnavailable`로 중지한다. 사용자 창의 포커스를 가져오는 방식으로 재시도하지 않는다.

### 검색·문서·결과

- `tool.read`는 DOCX·XLSX·PPTX와 macOS의 텍스트 PDF를 읽는다. 암호화된 PDF와 512쪽을 넘는 PDF는 거절한다. `outline:true`는 선언 후보와 줄 번호만 반환한다. `hash:true`는 파일 원본의 BLAKE3 지문과 결과를 반환한다. 문서·해시·구조 요약 입력은 최대 8 MiB다.
- `lmcp config set semantic true`는 macOS 영어 문장 임베딩이 설치된 경우에만 가능하다. `tool.find({query:"where is the local server started",path:"src",grep_keywords:["serve"]})`는 영어가 포함된 줄을 파일당 최대 24개, 총 256개까지 비교한다. `grep_keywords`를 지정하면 후보 중 해당 문자열을 포함한 줄을 먼저 보여준다. 잘림과 누락은 `scan`과 `truncated`에 표시한다. 문자 그대로 찾을 때는 `tool.grep`을 쓴다.
- `tool.read({path:"git://status"})`, `git://diff`, `git://log`는 첫 승인 폴더의 저장소를 읽는다. 연결된 작업 트리나 별도 객체 저장소 등 경로가 간접 참조인 경우 거절한다.
- `preview_bytes`를 지정하면 한도를 넘는 결과를 `local://ID.log`에 보관한다. `:30-80` 또는 `:bytes=0+4096`을 붙여 부분 조회한다. 보관 한도는 파일당 64 MiB, 총 256 MiB·1,024개, 최대 24시간이다. 권한 변경 후 이전 URI는 사용할 수 없다.
- 셀의 명시적 출력 한도는 16 MiB다. 클라이언트는 별도 메시지 한도가 있다. JS SDK의 stdio 수신 한도가 10 MiB라면 `new StdioClientTransport({command, args, maxBufferSize: 32 * 1024 * 1024})`처럼 늘리거나 결과를 나눠 읽는다. JSON 인코딩 후 크기도 고려한다.

### 작업 계획과 서비스

```javascript
// exec
text(await tool.todo({project:"app",op:"init",items:["build","verify"]}));
text(await tool.todo({project:"app",op:"done",task:"build",revision:1}));
store("result", {passed:true}, "app");
```

`tool.todo({project:"app"})`은 읽기 전용으로도 조회한다. 계획은 재시작 후에도 남는다. 기존 계획을 `init`으로 교체하려면 현재 `revision`이 필요하다. 단계별 계획은 `items` 대신 `list: [{phase:"Build",items:["compile","link"]}]`로 시작한다. `append`에 `phase`를 생략하면 진행 중인 단계나 마지막 단계에 추가한다. `start`는 작업 하나를 받는다. `done`, `drop`, `rm`은 `task`에 작업명 하나나 배열을 받으며, `phase`만 지정하면 단계 전체에 적용한다. `rm`은 삭제하고 `drop`은 `abandoned` 상태로 남긴다. 이 상태가 있는 계획은 이전 버전에서 읽을 수 없다.

`load("result","app")`로 읽는 공유 값은 메모리에만 남는다. 이름 있는 서비스는 `tool.bash({name:"dev",command:"npm run dev",ready:{log:"ready",host:"localhost",port:3000,timeout:30}})`처럼 실행한다. `host`는 `port`와 함께 쓰며 `localhost`나 루프백 IP만 허용한다. 로그와 포트를 모두 지정하면 두 조건이 모두 필요하다. 서비스에는 명령 자체의 `timeout`, `background`나 끝의 `&`를 넣지 않는다. `ready`를 확인한 뒤 사용한다.

## macOS ARM64 패키지

저장소에서 `bash scripts/package.sh`를 실행하면 `target/package/`에 실행 파일과 README·의존성 고지를 묶은 압축 파일과 SHA-256 검증 파일이 생긴다. 압축을 푼 뒤 `./lmcp --version`, `./lmcp doctor --json`으로 확인한다. 별도 Node나 Electron 설치는 필요 없다. Apple 공증이나 서비스 자동 설치는 하지 않는다.

## 호환성 기준

참조 구현은 Web GPT Agent `408421b6`의 `test/daemon-real-socket.test.ts`와 `test/daemon-runtime.test.ts`다. 실제 응답으로 상태를 확인하고, 인스턴스를 지정해 종료하며, 동일 디렉터리의 두 번째 소유자를 거절한다. 기존 토큰 방식 대신 Unix 사용자 인증과 파일 잠금을 사용한다. `wgpt daemon`의 설정이나 저장 파일은 읽지 않는다.

기존 본문 검색 `find`는 `tool.grep`으로, `tools.exec_command`와 `write_stdin`은 `tool.bash`와 `proc://`로 옮겼다.

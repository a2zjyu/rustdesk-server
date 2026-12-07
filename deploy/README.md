# 사내 배포용 이미지 빌드

레지스트리 없이 서버에서 직접 이미지를 빌드한다.

```bash
git clone --recurse-submodules https://github.com/a2zjyu/rustdesk-server
cd rustdesk-server
deploy/build.sh        # → a2z/rustdesk-server:<커밋12자리>
```

- 커밋 안 된 변경이 있거나, 하위 모듈(`libs/hbb_common`)이 준비되지 않았거나, 같은 태그의 이미지가 이미 있으면 빌드를 거부한다.
- 빌드에는 `deploy/Dockerfile.dockerignore`에 허용한 파일만 보낸다. 로컬에서 생긴 `id_ed25519`, `db_v2.sqlite3-wal` 같은 파일은 들어가지 않는다.
- 실행 이미지는 `FROM scratch`에 `hbbs`, `hbbr`, `hbbs-devices`만 담는다. 공식 classic 이미지와 같은 구조라 기존 compose 설정(비root 1001, 읽기 전용, `./data:/root`)을 그대로 쓴다.
- `target/`과 cargo 내려받기 폴더는 BuildKit 캐시에 남긴다. `build.rs`가 `src/version.rs`를 감시하므로 캐시가 있어도 새 소스에서는 이 파일을 다시 만든다.
- 테스트는 dev 프로필로 `cargo test --lib --tests`를 돌린다. `--bin hbbs`로 돌리면 0개가 실행되고, `--lib`만 쓰면 `tests/protobuf_recursion.rs`가 빠진다.

## 배포

`docker-compose.yml`에서 `image` 한 줄만 바꾼다. 공식 digest는 되돌리기용으로 주석에 남긴다.

```yaml
  # image: rustdesk/rustdesk-server@sha256:8ecdab65deb7c84652a626380e31d11a8f1fbafd97916d57f95c20628f943c00  # 공식 1.1.16
  image: a2z/rustdesk-server:<커밋12자리>
```

## 배포 후 확인

- `hbbs` 로그의 `Key:`가 기존 키(`18FnRRLE…`)와 같은지 확인한다. 같아야 클라이언트 설정을 바꾸지 않아도 된다.
- 시작할 때 `Failed to get machine uid` 오류가 한 줄 뜨는 것은 알려진 것이고 무시해도 된다.
- Change ID는 테스트 PC로 먼저 해 보고, 그다음 LTE 차량에서 해 본다. 차량은 IP가 바뀌어 거부될 수 있다.

## 장치 목록 서비스 (`hbbs-devices`)

같은 이미지에 `hbbs-devices`가 함께 들어 있다. 소스는 `devices/`(워크스페이스 멤버)이고, 리스너가 둘이다.

| 리스너 | 기본 주소 | 하는 일 | 열어 줄 범위 |
|---|---|---|---|
| 수집 `--ingest` | `0.0.0.0:21114` | 클라이언트가 보내는 `POST /api/heartbeat`, `POST /api/sysinfo`만 받는다 | 차량이 LTE로 들어오므로 외부 |
| 조회 `--view` | `127.0.0.1:21120` | 장치 목록 페이지(`/`)와 `GET /api/devices` | 사내망만 |

- 클라이언트는 API 서버 설정이 비어 있으면 `http://<ID 서버>:21114`로 15초마다 heartbeat를 보낸다. 클라이언트 설정은 바꾸지 않는다.
- 목록은 hbbs의 `peer` 테이블(`db_v2.sqlite3`, 읽기 전용으로 엶)이 기준이다. ID와 UUID가 `peer`와 모두 같은 장치가 보낸 것만 저장하므로, 등록되지 않은 ID로 보낸 요청은 목록에 나타나지 않는다.
- 받은 내용은 `db_devices.sqlite3`에 쌓인다. hbbs를 재시작해도 남는다.
- 클라이언트에는 빈 응답(`{}`, `OK`)만 돌려준다. heartbeat 응답에 `strategy`, `disconnect` 같은 키를 넣으면 클라이언트가 그대로 따르므로 넣지 않는다.

### compose

`hbbs` 서비스와 같은 설정(비root 1001, 읽기 전용, `./data:/root`)에 아래만 다르게 한다. 두 DB 파일은 작업 폴더(`/root`)에서 찾으므로 경로 옵션은 필요 없다.

```yaml
  hbbs-devices:
    container_name: hbbs-devices
    image: a2z/rustdesk-server:<커밋12자리>
    command: hbbs-devices --view 0.0.0.0:21120
    ports:
      - 21114:21114
      - <서버의 사내 IP>:21120:21120
    volumes:
      - ./data:/root
    restart: unless-stopped
```

- `./data`는 읽기 전용으로 마운트하지 않는다. `db_devices.sqlite3`를 여기에 쓰고, WAL 모드인 hbbs DB를 읽을 때도 `-shm` 파일에 접근해야 한다.
- 공유기·방화벽에서는 TCP 21114만 서버로 넘기고 21120은 넘기지 않는다.
- 조회 쪽은 접속한 주소가 `--view-allow`(기본값: 루프백과 사설 대역) 안에 있을 때만 응답하고, 나머지는 403이다. `X-Forwarded-For` 같은 헤더는 보지 않는다.
- 수집 쪽은 주소 하나(IPv6는 /64)당 10초에 300건(`--rate`)까지 받고, 본문은 8KB까지 받는다.

### 배포 후 확인

- 사내 PC에서 `http://<서버의 사내 IP>:21120/`이 열리고, 외부(LTE 테더링 등)에서는 21120에 닿지 않는지 확인한다.
- 차량을 켜고 1분 안에 "온라인"이 되는지, 끄고 1분 뒤 "오프라인"이 되는지 확인한다(`--online-secs`, 기본 60초).
- 행을 눌러 "신호를 보낸 IP"가 장치의 실제 주소인지 확인한다. 모든 장치가 Docker 게이트웨이 주소(`172.x.0.1`) 하나로 보이면 컨테이너가 접속 주소를 못 받는 것이다. 이때는 주소별 요청 제한과 `--view-allow`가 제 역할을 못 하므로 `network_mode: host`로 바꾸고 `--view <서버의 사내 IP>:21120`으로 띄운다.
- 켜져 있는데도 "보고 없음"으로 남는 장치는 그 장치에서 21114로 나가는 길이 막혔는지 본다.

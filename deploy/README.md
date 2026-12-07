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

## 차량 목록 서비스 (`hbbs-devices`)

같은 이미지에 `hbbs-devices`가 함께 들어 있다. 소스는 `devices/`(워크스페이스 멤버)이고, 리스너가 둘이다.

| 리스너 | 기본 주소 | 하는 일 | 열어 줄 범위 |
|---|---|---|---|
| 수집 `--ingest` | `0.0.0.0:21114` | 클라이언트가 보내는 `POST /api/heartbeat`, `POST /api/sysinfo`만 받는다 | 차량이 LTE로 들어오므로 외부 |
| 조회 `--view` | `127.0.0.1:21120` | 차량 목록 페이지(`/`), `GET /api/devices`, 차량 등록·해제 `POST`·`DELETE /api/vehicles` | 사내망만 (nginx를 거침) |

- 클라이언트는 API 서버 설정이 비어 있으면 `http://<ID 서버>:21114`로 15초마다 heartbeat를 보낸다. 클라이언트 설정은 바꾸지 않는다.
- 차량으로 등록된 장치만 다룬다. 등록되는 길은 둘이다.
  - 자동: 차량 설치 스크립트(v1.3 이상)가 클라이언트 옵션 `preset-note`를 `vehicle`로 넣는다. 클라이언트는 이 값을 sysinfo에 실어 보내고, 서비스는 그 값이 있는 장치를 차량으로 등록한다. 그 전에 설치한 차량은 차량에서 `sudo rustdesk --option preset-note vehicle`을 한 번 실행하면 2분 안에 등록된다.
  - 수동: 페이지에서 차량의 RustDesk ID를 입력한다. 표시를 넣지 못한 차량에 쓴다.
- 어느 쪽이든 hbbs의 `peer` 테이블(`db_v2.sqlite3`, 읽기 전용으로 엶)에 있는 장치만 등록된다. 등록은 `db_devices.sqlite3`에 `peer`의 guid 기준으로 저장하므로 장치 ID를 바꿔도 남는다.
- 등록하지 않은 장치(개인 PC 등)는 ID를 포함해 아무것도 페이지와 `GET /api/devices`에 나오지 않고, 그 장치가 보낸 heartbeat·sysinfo도 저장하지 않는다. 등록된 차량이라도 ID와 UUID가 `peer`와 모두 같은 장치가 보낸 것만 저장한다.
- 받은 내용은 `db_devices.sqlite3`에 쌓인다. hbbs를 재시작해도 남는다. 차량 등록을 해제하면 그 장치가 보낸 내용도 지운다. 차량 표시가 있는 장치는 해제해도 다음 sysinfo(2분 안) 때 다시 등록되므로, 완전히 빼려면 그 장치에서 `sudo rustdesk --option preset-note ""`로 표시를 지운다.
- 로그인이 없어서 페이지를 볼 수 있는 사람은 누구나 차량을 등록·해제할 수 있다. 개인 PC의 ID를 아는 사람이 그 ID를 차량으로 등록하면 그 PC의 정보가 보이게 된다.
- 이전 버전에서 올릴 때는 이미지와 함께 `deploy/docker-compose.devices.yml`도 새 것으로 바꾼다. nginx가 넘기는 경로가 `/api/devices/kind`에서 `/api/vehicles`로 바뀌어서, 예전 파일로는 차량 등록·해제가 404로 막힌다.
- 구분(차량/사용자 PC)을 표시하던 이전 버전에서 올리면, 차량으로 표시해 둔 장치는 등록된 차량으로 넘어오고 그동안 쌓인 보고는 PC 것이 섞여 있어 모두 지운다. 차량은 heartbeat를 15초, sysinfo를 2분 안에 다시 보낸다.
- 클라이언트에는 빈 응답(`{}`, `OK`)만 돌려준다. heartbeat 응답에 `strategy`, `disconnect` 같은 키를 넣으면 클라이언트가 그대로 따르므로 넣지 않는다.

### compose

`deploy/docker-compose.devices.yml`에 `hbbs-devices`와 그 앞에 두는 nginx(`devices-nginx`)가 들어 있다. 서버의 기존 compose 폴더에서 기존 파일에 덧붙여 띄운다.

```bash
DEVICES_IMAGE=a2z/rustdesk-server:<커밋12자리> \
DEVICES_PAGE_ADDR=<서버의 사내 IP>:80 \
docker compose -f docker-compose.yml -f <레포>/deploy/docker-compose.devices.yml up -d
```

- 두 값은 compose 폴더의 `.env`에 적어 두어도 된다. `DEVICES_PAGE_ADDR`를 주지 않으면 `127.0.0.1:8080`에만 열려 서버 자신만 볼 수 있다.
- 조회 페이지는 nginx를 거쳐서만 들어온다. `hbbs-devices`의 21120은 호스트에 게시하지 않고, nginx가 compose 네트워크 안에서 `/`, `/api/devices`, `/api/vehicles`만 넘긴다.
- 사내망 제한은 nginx의 `allow`/`deny`가 맡는다(기본값: 루프백과 사설 대역, 나머지는 403). 사내 대역이 정해져 있으면 파일에서 그 대역만 남긴다. nginx 뒤에서는 `hbbs-devices`가 보는 접속 주소가 nginx 컨테이너라서 `--view-allow`는 걸러 주지 못한다.
- 수집(21114)은 nginx를 거치지 않고 `hbbs-devices`가 직접 받는다. 주소 하나(IPv6는 /64)당 10초에 300건(`--rate`), 본문 8KB까지다.
- `hbbs-devices`는 `hbbs`와 같은 설정(비root 1001, 읽기 전용, `./data:/root`)으로 뜬다. `./data`는 읽기 전용으로 마운트하지 않는다. `db_devices.sqlite3`를 여기에 쓰고, WAL 모드인 hbbs DB를 읽을 때도 `-shm` 파일에 접근해야 한다.
- 공유기·방화벽에서는 TCP 21114만 서버로 넘기고, nginx 포트는 넘기지 않는다.
- nginx 설정을 compose 파일 안에 적었으므로 Docker Compose 2.23.1 이상이 필요하다.

### 배포 후 확인

- 사내 PC에서 `http://<서버의 사내 IP>/`가 열리고, 외부(LTE 테더링 등)에서는 닿지 않는지 확인한다.
- 차량 표시가 있는 차량이 2분 안에 목록에 나타나는지 확인한다. 표시가 없는 차량은 페이지에서 RustDesk ID로 등록한다. 켜져 있는 차량이 1분 안에 "온라인"이 되는지, 끄고 1분 뒤 "오프라인"이 되는지 확인한다(`--online-secs`, 기본 60초).
- 행을 눌러 "신호를 보낸 IP"가 장치의 실제 주소인지 확인한다. 모든 장치가 Docker 게이트웨이 주소(`172.x.0.1`) 하나로 보이면 컨테이너가 접속 주소를 못 받는 것이다. 이때는 주소별 요청 제한과 nginx의 `allow`/`deny`가 제 역할을 못 하므로 두 서비스를 `network_mode: host`로 바꾼다.
- 켜져 있는데도 "보고 없음"으로 남는 차량은 공유기·방화벽에서 TCP 21114가 서버로 넘어오는지, 그 차량에서 21114로 나가는 길이 막혔는지 본다.

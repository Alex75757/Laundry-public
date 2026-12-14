# Laundry Kiosk / Laundry-LLM

Backend and infrastructure for a self-service laundry: machine control over MQTT, payments (card/cash), admin panel, kiosk UI, fiscalization, and monitoring.

## Stack

- **Backend:** Rust (`axum`, `sqlx`, `tokio`, `rumqttc`) — service `app` (`laundry-stats`)
- **DB:** PostgreSQL 16 + `pg_cron` + `pg_partman` (monthly partitions for `machine_events`)
- **MQTT:** Mosquitto with Dynamic Security (TLS)
- **Frontend:** Vue 3 + Vite
  - Admin SPA (`frontend/`, served by `app`/nginx admin image)
  - Kiosk SPA (`frontend/src/kiosk/`, served by `kiosk` container)
- **Hardware/services:** `cashcode-service`, `printer-service`, `card-service`
- **Monitoring:** Prometheus + Grafana

## Architecture

```text
[Admin browser] --HTTP :8080--> [admin nginx] --/api /auth /stats /emulator-->+
[Kiosk browser] --HTTP :8081--> [kiosk nginx] --/api/kiosk /emulator---------->|
                                                                               v
                                                                  +---------------------------+
                                                                  | app (Rust, axum)          |
                                                                  |---------------------------|
                                                                  | HTTP API                  |
                                                                  | MQTT listener (events)    |
                                                                  | MQTT provisioner ($CONTROL)|
                                                                  | start_retry worker        |
                                                                  | cash_handler poller       |
                                                                  | fiscal worker             |
                                                                  +--+----+----+----+----+----+
                                                                     |    |    |    |    |
                                                          SQLx <-----+    |    |    |    +-----> HTTP: printer-service
                                                                         |    |    |
                                                                         |    |    +----------> HTTP: card-service
                                                                         |    +---------------> HTTP: cashcode-web/service
                                                                         |
                                                      MQTT TLS :8883 <---+---> [mosquitto (Dynamic Security)]
                                                                         |            ^
                                                                         |            |
                                                                         +------------+
                                                           publish: laundry/{id}/commands
                                                           subscribe: laundry/+/events

                                                              +-----------------------------+
                                                              | ESP32 emulator / machine    |
                                                              | subscribes commands         |
                                                              | publishes cycle/heartbeat   |
                                                              +--------------+--------------+
                                                                             |
                                                                             +--> MQTT broker

+-----------+      SQL       +---------------------------+
| migrate   +--------------->| PostgreSQL                |
| (one-shot)|                | + pg_cron + pg_partman    |
+-----------+                +---------------------------+

[app /metrics] --scrape--> [Prometheus :9090] --query--> [Grafana :3000]
```

## Repository layout

- `src/` — Rust backend (`http.rs` admin API, `kiosk.rs` kiosk API, `mqtt.rs`, `db.rs`, `pricing.rs`, `fiscal.rs`, etc.)
- `frontend/` — Vue admin + kiosk frontends
- `migrations/` — SQLx migrations
- `mosquitto/` — Mosquitto config/certs source
- `prometheus/` — Prometheus config
- `emulator/` — ESP32 emulator
- `docker-compose.yml` / `Dockerfile*` — container setup
- `setup-ubuntu.sh` — Ubuntu deployment/bootstrap script

## Services (Docker Compose)

| Service | Purpose | Default port |
|---|---|---|
| `postgres` | PostgreSQL | `127.0.0.1:5432` |
| `mosquitto` | MQTT broker (TLS) | `${MQTT_PORT:-8883}` |
| `migrate` | one-shot DB migrations | - |
| `app` | Rust backend/API | internal `8080` |
| `admin` | Admin web UI (nginx) | `8080` |
| `kiosk` | Kiosk web UI (nginx) | `8081` |
| `cashcode-service` | Cash validator bridge | internal |
| `printer-service` | Receipt printer API | `3001` |
| `card-service` | Card terminal API | `127.0.0.1:3002` |
| `prometheus` | Metrics scrape/storage | `127.0.0.1:9090` |
| `grafana` | Dashboards | `127.0.0.1:3000` |
| `esp32-emulator-1/2` | Machine emulators | - |

## Requirements

- Docker + Docker Compose v2
- OpenSSL (cert/key generation)
- Rust toolchain (for local backend dev)
- Node.js/npm (for local frontend dev)

## Configuration

Create `.env` in the project root (used by Docker Compose / app). Required values include:

```env
POSTGRES_PASSWORD=...
MQTT_USERNAME=laundry-stats
MQTT_PASSWORD=...
MQTT_PROVISIONER_USERNAME=provisioner
MQTT_PROVISIONER_PASSWORD=...
MQTT_ADMIN_PASSWORD=...
ADMIN_REGISTRATION_KEY=...
SECRET_KEY=<base64, 32 bytes when decoded>
KIOSK_TOKEN=...
JWT_PRIVATE_KEY_PATH=/app/keys/jwt_private.pem
JWT_PUBLIC_KEY_PATH=/app/keys/jwt_public.pem
```

For kiosk frontend build/dev, set `frontend/.env`:

```env
VITE_KIOSK_TOKEN=<same as KIOSK_TOKEN>
```

Notes:
- `SECRET_KEY` must decode to exactly 32 bytes.
- `MQTT_*_PASSWORD` and `ADMIN_REGISTRATION_KEY` should be strong (>= 12 chars).
- Mosquitto TLS certs and JWT keys must be prepared and mounted via named volumes (see `setup-ubuntu.sh` / `README.md.old`).

## Quick start (Docker)

1. Prepare `.env` and `frontend/.env`.
2. Generate Mosquitto certs (`mosquitto/certs`) and JWT keys (`keys/`).
3. Initialize Mosquitto Dynamic Security config (`mosquitto/config/dynamic-security.json`).
4. Fill named volumes (`mosquitto_*`, `app_certs`, `app_keys`, `prometheus_config`).
5. Start services:

```bash
docker compose up -d --build
docker compose ps
```

6. Provision MQTT clients/roles (`laundry-stats`, `provisioner`) in Mosquitto Dynamic Security.
7. Create first admin:

```bash
curl -X POST http://localhost:8080/auth/register \
  -H "Content-Type: application/json" \
  -H "X-Admin-Key: <ADMIN_REGISTRATION_KEY>" \
  -d '{"username":"admin","password":"strongPass123","role":"admin"}'
```

For a full step-by-step deployment/runbook (Windows/Ubuntu, volumes, provisioning, troubleshooting), see `README.md.old`.

## Local development

### Backend

```bash
cargo run
```

Run migrations only:

```bash
cargo run -- migrate
```

### Admin frontend

```bash
cd frontend
npm install
npm run dev
```

Vite dev server proxies API/auth routes to `http://localhost:8080` (see `frontend/vite.config.js`).

### Kiosk frontend

```bash
cd frontend
npx vite --config vite.kiosk.config.js
```

## ESP32 firmware flashing (PlatformIO)

Use this for the real ESP32 machine controller firmware (a separate PlatformIO project). `emulator/` in this repo is a server-side MQTT emulator, not ESP32 firmware.

1. Install [PlatformIO Core](https://platformio.org/install/cli) (`pip install platformio`) or VS Code + PlatformIO IDE.
2. Open the firmware project and configure `platformio.ini` / firmware secrets (Wi-Fi, MQTT host/port, machine ID, MQTT credentials, TLS CA/cert as required).
3. Connect ESP32 by USB and find the serial port:

```bash
pio device list
```

4. Build and upload (add `-e <env>` if the project has multiple environments):

```bash
pio run
pio run -t upload --upload-port <PORT>
```

5. Check logs:

```bash
pio device monitor --port <PORT> --baud 115200
```

Notes:
- Use MQTT credentials/ACL provisioned for the same machine ID (`laundry/{id}/commands`, `laundry/{id}/events`).
- Broker TLS port is `${MQTT_PORT:-8883}`; the device must trust the same CA used by Mosquitto.
- After flashing, verify MQTT connection and `heartbeat`/`cycle_started`/`cycle_finished` events in broker/app logs.

## Main endpoints / UI

- Admin UI: `http://localhost:8080/`
- Kiosk UI: `http://localhost:8081/kiosk`
- Health: `GET /health`
- Readiness: `GET /readyz` (checks DB partition coverage)
- Metrics: `GET /metrics` (Prometheus format)
- Kiosk API: `/api/kiosk/*` (requires `X-Kiosk-Token`)
- Admin API: `/api/*`, `/auth/*` (JWT cookie + CSRF for state-changing requests)

## Manual machine release (admin)

If a machine is stuck as `busy` (for example, payment/start flow was interrupted and no `cycle_finished`/`cycle_failed` event was recorded), an admin can release it manually.

- **UI:** Admin panel (`/machines`) -> **Release** button (visible only for `busy` machines). The UI asks for confirmation.
- **API:** `POST /api/machines/{id}/release` (admin role required).

What it does (transaction in DB):
- `pending` orders for this machine -> `cancelled`
- pending `start_retries` for this machine's `paid` orders -> `cancelled` (prevents a delayed auto-start after manual release)
- machine status `busy` -> `free`
- `paid` orders are **not** changed (payment history is preserved)

Use this only when the physical machine is actually idle. If the machine is still running, manual release will make it available for a new order before the real cycle ends.

## Operations

```bash
# logs
docker compose logs -f app
docker compose logs -f mosquitto

# rebuild app only
docker compose up -d --build app

# rebuild kiosk only
docker compose build --no-cache kiosk
docker compose up -d --force-recreate kiosk

# apply migrations
docker compose run --rm migrate
```

## Notes

- `app` validates MQTT TLS CA (`MQTT_CA_PATH`) and JWT key files on startup.
- `start_retry` worker retries machine start commands; `cash_handler` polls cash validator service.
- `machine_events` is partitioned; keep `pg_partman` maintenance healthy (`/readyz` will fail when partition coverage is too short).

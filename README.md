# laundry-stats

Self-service laundry statistics and control service. Accepts events from controllers over MQTT (TLS + password), stores them in a partitioned PostgreSQL table, exposes aggregates over HTTP with JWT authentication (RS256, httpOnly cookie), and sends commands back to machines. The Mosquitto Dynamic Security Plugin provisions MQTT users, roles and ACLs automatically when machines are created via the web UI. MQTT passwords for machines are stored encrypted (AES-256-GCM) and shown in the web UI on demand.

Two frontends are served:

- **Admin SPA** — `http://localhost:8080/` (Rust/axum, `dist`).
- **Kiosk SPA** — `http://localhost:8081/kiosk` (Nginx, `dist-kiosk`). The kiosk is isolated: it is not available on `:8080`, and its API (`/api/kiosk/*`) is authenticated by `X-Kiosk-Token`, not JWT.

## Requirements

- Docker Engine 20.10+
- Docker Compose v2
- OpenSSL (for keys and certificates)
- Free ports: `5432` (PostgreSQL), `8883` (MQTT), `8080` (admin HTTP), `8081` (kiosk HTTP), `9090` (Prometheus, optional), `3000` (Grafana, optional)

## Platform notes

Commands are written for **bash** (Linux, macOS, WSL, or Git Bash on Windows) and **PowerShell** where noted. On Windows:

- **Git Bash** — for `openssl` and `mosquitto_ctrl` with `$CONTROL` escaping.
- **PowerShell** — for `docker compose exec`, `docker run` (volume filling), because Git Bash (MinTTY) may fail with `CreateProcessW ... errno 13` or hang on TTY.
- **`curl.exe`** — в PowerShell `curl` — алиас `Invoke-WebRequest`; используйте `curl.exe` для настоящего curl.

## Architecture

```
┌─────────────┐   MQTT/TLS    ┌──────────────┐    SQL     ┌──────────────────┐
│ Controllers │ ────────────► │ Mosquitto    │ ─────────► │  laundry-stats   │
│ (washers)   │   :8883       │ (broker)     │            │  (Rust/axum)     │
└─────────────┘               └──────────────┘            └────────┬─────────┘
       ▲                              ▲                            │
       │  commands                    │  ACL (dynamic)             │
       └──────────────────────────────┴────────────────────────────┘
                                                                   │
                                          ┌────────────────────────┼────────────────────────┐
                                          ▼                        ▼                        ▼
                                   ┌─────────────┐        ┌─────────────────┐      ┌──────────────┐
                                   │ PostgreSQL  │        │  HTTP :8080     │      │  /metrics    │
                                   │ + pg_partman│        │  (JWT RS256)    │      │  Prometheus  │
                                   │ + pg_cron   │        │  Admin SPA      │      │  scrape      │
                                   │ + retries   │        └─────────────────┘      └──────────────┘
                                   │ + archive   │
                                   └─────────────┘

┌─────────────────┐   HTTPS   ┌──────────────────┐   HTTP (proxy)   ┌──────────────────┐
│ Kiosk SPA       │ ────────► │ Nginx (kiosk)    │ ───────────────► │  laundry-stats   │
│ (Vue, :8081)    │           │ :8081 → :80      │  /api/kiosk/*    │  :8080           │
└─────────────────┘           └──────────────────┘                  └──────────────────┘
```

Two MQTT clients are used by `laundry-stats`:

- **`laundry-stats`** — main client. Subscribes to `laundry/+/events`, publishes to `laundry/+/commands` and (for `payment_received`) to `laundry/+/events`. It **never** touches `$CONTROL`.
- **`provisioner`** — dedicated client that only talks to `$CONTROL/dynamic-security/v1` (createClient, createRole, addRoleACL, addClientRole, deleteClient, deleteRole). Used **only** during machine provisioning. If the plugin disconnects it, the main client is unaffected.

- **MQTT listener**: validates `ts` (max +1h future, max 30d past), writes idempotently (`ON CONFLICT (event_id, ts) DO NOTHING`), updates `machine_last_seen`, releases the machine on `cycle_finished`/`cycle_failed`.
- **PostgreSQL**: `machine_events` partitioned monthly via `pg_partman`; `pg_cron` calls `CALL partman.run_maintenance_proc()` daily. `machines.status` (`free`/`busy`) is updated atomically via `try_acquire_machine`. Each event carries `order_id` (except `heartbeat`), linking cycles to orders. Partitions older than `retention` (6 months) are moved to the `archive` schema (`retention_schema = 'archive'`, `retention_keep_index = false`).
- **Machine passwords**: generated (12–15 chars) on creation, encrypted with AES-256-GCM using `SECRET_KEY` from `.env`, stored in `machines.mqtt_password_encrypted`. Decrypted on `GET /api/machines` and shown in the UI.
- **Orders**: `orders` table stores `id`, `machine_id`, `amount_rub`, `status` (`pending`/`paid`/`failed`/`cancelled`), `payment_id`, `qr_url`, `paid_at`. Each paid order publishes `payment_received` and `start`, and schedules a **start-retry**.
- **Start retry**: `start_retries` table + background worker. If `cycle_started` does not appear within 30 s / 2 min / 10 min after `start`, the worker re-publishes `start`. After 3 attempts, the row is marked `exhausted` for manual review. Protects against «paid but the machine never started» (offline controller, broker blip, firmware hang).
- **HTTP (axum)**: `/health`, `/readyz`, `/auth/*`, `/api/machines`, `/api/kiosk/*`, `/stats/*`, `/emulator/*`, `/metrics`.
- **JWT**: RS256, httpOnly cookie. **CSRF**: double-submit cookie (excluded for `/api/kiosk/*`, `/emulator/*`).
- **Rate limiting**: `tower-governor` on `/auth/*` (burst 2, 4/sec).
- **Metrics**: `axum-prometheus` + `metrics`. Prometheus scrapes `/metrics`. `metrics` crate version must match between `axum-prometheus` and `Cargo.toml` (`cargo tree -i metrics` must show one version).
- **Admin SPA**: Vue 3 (Composition API) built with Vite, served by axum from `dist`.
- **Kiosk SPA**: Vue 3 module in `frontend/src/kiosk/`, built separately into `dist-kiosk`, served by Nginx on `:8081`.
- **ESP32 emulator**: `emulator/` — Rust service that subscribes to `laundry/+/commands` and publishes `cycle_started`/`cycle_finished` to `laundry/+/events`, simulating a machine. Preserves `order_id` from `start` and includes it in `cycle_started`/`cycle_finished`. Duplicate `start` for the same `order_id` is ignored (idempotency on the emulator side). Two instances can run in parallel (`esp32-emulator-w1`, `esp32-emulator-w6`), each listening to its own machine.

## Docker volumes

All persistent data and config live in **named volumes**, not in project files. This keeps the containers self-contained and makes moving to another host (test stand, new installation) a matter of exporting/importing volumes, not copying files.

| Volume | Mounted at | Contents | Owner |
|---|---|---|---|
| `postgres_data` | `/var/lib/postgresql/data` | PostgreSQL data | `postgres` (image default) |
| `app_certs` | `/app/certs` (app, emulators) | `ca.crt` | `root` (read-only) |
| `app_keys` | `/app/keys` (app) | `jwt_private.pem`, `jwt_public.pem` | `root` (read-only) |
| `mosquitto_certs` | `/mosquitto/certs` (mosquitto) | `ca.crt`, `server.crt`, `server.key` | `1883:1883` (mosquitto) |
| `mosquitto_config` | `/mosquitto/config` (mosquitto) | `mosquitto.conf`, `dynamic-security.json` | `1883:1883` for `dynamic-security.json` |
| `prometheus_config` | `/etc/prometheus` (prometheus) | `prometheus.yml` | `root` (read-only) |
| `prometheus_data` | `/prometheus` | Prometheus TSDB | `nobody` (image default) |
| `grafana_data` | `/var/lib/grafana` | Grafana DB, dashboards | `grafana` (image default) |

**Important:** named volumes are created **empty**. Unlike bind mounts, they do not pick up files from `./mosquitto/`, `./keys/`, etc. automatically. You must fill them once (see Step 0.5). If a volume is empty, the container fails with `No such file or directory`, `Unable to load CA certificates`, or `Permission denied`.

## End-to-end architecture

The full chain from a customer at the kiosk to the physical machine:

```
┌─────────────────┐   HTTPS    ┌──────────────────┐   MQTT/TLS   ┌──────────────┐   MQTT/TLS   ┌──────────────┐
│ Kiosk (Vue)     │ ─────────► │  laundry-stats   │ ───────────► │  Mosquitto   │ ───────────► │  ESP32       │
│ /kiosk (:8081)  │ ◄───────── │  (Rust/axum)     │ ◄─────────── │  (broker)    │ ◄─────────── │  (machine)   │
└─────────────────┘  status    └────────┬─────────┘   commands   └──────────────┘   events     └──────┬───────┘
                                         │                                                             │
                                         │ SQL                                                         │ GPIO
                                         ▼                                                             ▼
                                  ┌─────────────┐                                              ┌──────────────┐
                                  │ PostgreSQL  │                                              │ Machine PCB  │
                                  │ + pg_partman│                                              │ (pulse/start)│
                                  │ + pg_cron   │                                              └──────────────┘
                                  │ + retries   │
                                  │ + archive   │
                                  └─────────────┘
```

**Roles:**

- **Kiosk (Vue, `:8081`)** — customer-facing UI in the laundry. Shows free machines (`status = 'free'`), creates an order, opens the emulator payment page, displays status. Talks only to `laundry-stats` over HTTPS with a `X-Kiosk-Token`. No direct MQTT or DB access.
- **`laundry-stats`** — orchestrator. Validates kiosk token, atomically acquires the machine (`try_acquire_machine`), creates an order, calls the payment provider (emulator), publishes `payment_received` and `start` to `laundry/{machine_id}/commands`, stores order status, schedules a start-retry, releases the machine on `cycle_finished`/`cycle_failed`.
- **Mosquitto** — MQTT broker with TLS and Dynamic Security Plugin. Each machine (ESP32) has its own MQTT user and ACL: publish only to its `laundry/{id}/events`, subscribe only to its `laundry/{id}/commands`. `laundry-stats` has `subscribePattern` on `laundry/+/events`, `publishClientSend` on `laundry/+/events` (for `payment_received`) and `laundry/+/commands` (for `start`).
- **ESP32** — on-machine controller. Subscribes to `laundry/{id}/commands`, drives a relay to emulate the machine's «start» / coin pulse, reads a current sensor (ACS712/SCT-013), publishes `cycle_started` / `cycle_finished` / `heartbeat` back to MQTT. Includes `order_id` (from `start`) in `cycle_started`/`cycle_finished`.
- **Machine PCB** — the physical control board. ESP32 does **not** drive the motor directly; it only closes the pulse/start input via an opto-isolated relay.
- **PostgreSQL** — stores `machines` (with `status`), `users`, `machine_events` (partitioned, with `order_id`), `machine_last_seen`, `orders`, `start_retries`. Partitions older than 6 months are moved to `archive` schema.
- **Emulator** — `/emulator/pay/{payment_id}` and `/emulator/webhook` simulate the payment provider. The page is served from `src/templates/emulator_pay.html` (via `include_str!`), so JS is not affected by Rust `format!` escaping. `window.close()` closes the emulator tab after the webhook.
- **ESP32 emulator** (`emulator/`) — Rust service that subscribes to `laundry/+/commands` and publishes `cycle_started`/`cycle_finished` to `laundry/+/events`, simulating a machine without real hardware.

**Data flow (one wash):**

1. Customer taps a free machine on the kiosk.
2. Kiosk calls `POST /api/kiosk/order` (with `X-Kiosk-Token`). `laundry-stats` atomically acquires the machine (`status = 'busy'`), creates an order (`pending`), returns a `qr_url` to the emulator page.
3. Customer opens the emulator page and clicks «Оплатить» (or «Отказать»).
4. **«Оплатить»**: `emulator_webhook` marks the order `paid`, publishes `payment_received` (to `laundry/{id}/events`, with `order_id`, `event_id = UUID v5 from order.id`) and `start` (to `laundry/{id}/commands`, with `order_id`), and schedules a start-retry in `start_retries` (30 s). If `payment_received` cannot be published, the webhook returns `500` and does **not** publish `start`.
5. ESP32 emulator receives `start`, preserves `order_id`, publishes `cycle_started` (with `order_id`), waits `CYCLE_DURATION_SEC`, publishes `cycle_finished` (with `order_id`).
6. `laundry-stats` stores events in `machine_events` (with `order_id`), updates `machine_last_seen`, releases the machine (`status = 'free'`) on `cycle_finished`. The start-retry worker sees `cycle_started` for this `order_id` and closes the retry (`done`).
7. Kiosk polls `GET /api/kiosk/machines` every 5 seconds and sees the machine as `free` again.
8. **«Отказать»**: `emulator_webhook` releases the machine (`status = 'free'`) and marks the order `failed`; no `start`, no events.

**If `cycle_started` does not appear** (controller offline, broker blip, firmware hang):

- The start-retry worker re-publishes `start` after 30 s, 2 min, 10 min.
- If `cycle_started` appears at any point, the retry is closed (`status = 'done'`).
- After 3 attempts without `cycle_started`, the row is marked `exhausted` — visible for manual review via SQL (`SELECT * FROM start_retries WHERE status = 'exhausted'`).
- The emulator/ESP32 ignores duplicate `start` for the same `order_id` (idempotency on the machine side), so a retry does not start a second cycle.

**What lives on the machine (ESP32):**

- ESP32 (Wi-Fi, MQTT/TLS client).
- Opto-isolated relay module (start/pulse input).
- Current sensor (ACS712 or SCT-013) for real cycle detection.
- 220V → 5V power supply (e.g. Hi-Link HLK-PM01).
- Harness to the machine's pulse/coin connector (model-specific).

> ESP32 never connects to 220V or motor circuits directly. Only the relay contacts touch the machine's low-voltage control input, and only through an opto-isolator.

**Kiosk endpoints:**

- `GET /api/kiosk/machines` — list of machines with `id`, `kind`, `location`, `status` (`free` / `busy`), no admin fields.
- `POST /api/kiosk/order` — create an order, return `order_id`, `qr_url`, `payment_id`. Returns `409` if the machine is `busy` or `archived`.
- `GET /api/kiosk/order/{id}` — order status (`pending` / `paid` / `failed` / `cancelled`).
- `POST /api/kiosk/order/{id}/cancel` — cancel a `pending` order, release the machine.

All kiosk endpoints require `X-Kiosk-Token` (value from `KIOSK_TOKEN` in `.env`). They are **not** protected by JWT — the kiosk is a separate trust boundary.

## Installation

### Step 0. Prepare the shell

Open **Git Bash** in the project directory:

```bash
cd /c/Users/Alexei/Job/Laundry-DeepSeek
```

Define a shortcut for OpenSSL:

```bash
OPENSSL="/c/Program Files/Git/usr/bin/openssl.exe"
[ -x "$OPENSSL" ] || { echo "openssl not found. Install Git for Windows."; exit 1; }
```

> For `docker run` (volume filling) and `docker compose exec`, use **PowerShell** — Git Bash may fail with `CreateProcessW ... errno 13` or hang on TTY.

### Step 1. Clone the repository

```bash
git clone <repo-url> laundry-stats
cd laundry-stats
```

### Step 2. Create `.env`

```bash
cp .env.example .env
```

Set at least:

```env
POSTGRES_PASSWORD=<strong-password>
MQTT_USERNAME=laundry-stats
MQTT_PASSWORD=<strong-password-for-laundry-stats>
MQTT_PROVISIONER_USERNAME=provisioner
MQTT_PROVISIONER_PASSWORD=<strong-password-for-provisioner>
MQTT_ADMIN_PASSWORD=strongPass123
ADMIN_REGISTRATION_KEY=<long-random-string>
SECRET_KEY=<base64-encoded-32-bytes>
KIOSK_TOKEN=<long-random-string>
EMULATOR_MACHINE_PASSWORD_W1=<пароль w1 из UI>
EMULATOR_MACHINE_PASSWORD_W6=<пароль w6 из UI>
CYCLE_DURATION_SEC=10
```

Generate random strings:

```bash
"$OPENSSL" rand -base64 48   # for passwords, ADMIN_REGISTRATION_KEY, KIOSK_TOKEN
"$OPENSSL" rand -base64 32   # for SECRET_KEY only (must decode to 32 bytes)
```

> **Important:** `MQTT_USERNAME` must be `laundry-stats`, `MQTT_PROVISIONER_USERNAME` must be `provisioner`. MQTT passwords and `ADMIN_REGISTRATION_KEY` must be at least **12 characters**. `SECRET_KEY` must be **exactly 32 bytes after base64 decoding** (44 chars ending with `=`). If it decodes to 48 bytes, the app panics with `SECRET_KEY must be 32 bytes`.

> `DATABASE_URL`, `MQTT_HOST`, `MQTT_CA_PATH` in `.env` are **not used** — they are set in `docker-compose.yml`. Do not duplicate them in `.env` (or set them to `postgres`, `mosquitto`, `/app/certs/ca.crt` if you do).

### Step 3. Create `frontend/.env` for the kiosk

```bash
cat > frontend/.env <<EOF
VITE_KIOSK_TOKEN=<same KIOSK_TOKEN as in root .env>
EOF
```

> **Important:** Vite exposes only variables prefixed with `VITE_`. The root `.env` `KIOSK_TOKEN` is **not** visible to the frontend, so `frontend/.env` is required. The value must match the root `KIOSK_TOKEN`.

> `frontend/.env` must not be committed to git.

### Step 4. Generate Mosquitto certificates (TLS)

> Git Bash converts `/CN=...` into a Windows path. Use `MSYS_NO_PATHCONV=1` for every `openssl` call with `/...`.

```bash
mkdir -p mosquitto/certs && cd mosquitto/certs

MSYS_NO_PATHCONV=1 "$OPENSSL" req -new -x509 -days 3650 -extensions v3_ca \
  -keyout ca.key -out ca.crt -subj "/CN=Laundry-CA"

"$OPENSSL" genrsa -out server.key 2048

MSYS_NO_PATHCONV=1 "$OPENSSL" req -new -out server.csr -key server.key \
  -subj "/CN=mosquitto" \
  -addext "subjectAltName=DNS:mosquitto,DNS:localhost"

cat > san.cnf <<'EOF'
subjectAltName=DNS:mosquitto,DNS:localhost
EOF

"$OPENSSL" x509 -req -in server.csr -CA ca.crt -CAkey ca.key \
  -CAcreateserial -out server.crt -days 3650 \
  -extfile san.cnf

cd ../..
```

Verify SAN (from the project root):

```bash
"$OPENSSL" x509 -in mosquitto/certs/server.crt -text -noout | grep -A1 "Subject Alternative Name"
# Expected: DNS:mosquitto, DNS:localhost
```

### Step 5. Generate RSA keys for JWT (RS256)

```bash
mkdir -p keys

"$OPENSSL" genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
  -out keys/jwt_private.pem

"$OPENSSL" rsa -in keys/jwt_private.pem -pubout -out keys/jwt_public.pem

"$OPENSSL" rsa -in keys/jwt_private.pem -check
# Expected: RSA key ok
```

> `keys/jwt_private.pem` is a secret. Do not commit `keys/`.

### Step 6. Configure Mosquitto with Dynamic Security Plugin

**6.1. Initialise the plugin (one time)**

```bash
MSYS_NO_PATHCONV=1 docker run --rm --user mosquitto \
  -v "$(pwd)/mosquitto/config:/mosquitto/config" \
  eclipse-mosquitto:2 \
  mosquitto_ctrl dynsec init /mosquitto/config/dynamic-security.json admin "пароль-из-env"
```

Replace `"пароль-из-env"` with `MQTT_ADMIN_PASSWORD` (≥12 chars).

**6.2. `mosquitto/config/mosquitto.conf`**

```conf
plugin /usr/lib/mosquitto_dynamic_security.so
plugin_opt_config_file /mosquitto/config/dynamic-security.json
enable_control_api true

listener 8883
cafile /mosquitto/certs/ca.crt
certfile /mosquitto/certs/server.crt
keyfile /mosquitto/certs/server.key
tls_version tlsv1.2
```

> Do **not** add `password_file`, `acl_file`, or `per_listener_settings true` — they conflict with the plugin.

**6.3. Volumes**

`mosquitto/config` and `mosquitto/certs` are named volumes (`mosquitto_config`, `mosquitto_certs`), not bind mounts. Fill them in Step 0.5.

### Step 0.5. Fill named volumes (once, before first start)

Named volumes are created **empty**. Fill them with files from `./mosquitto/`, `./keys/`, `./prometheus/`. Run in **PowerShell**:

```powershell
# mosquitto_certs — ca.crt, server.crt, server.key (owner 1883)
docker run --rm `
  -v laundry-llm_mosquitto_certs:/dest `
  -v "${PWD}/mosquitto/certs:/src:ro" `
  alpine sh -c "cp /src/ca.crt /src/server.crt /src/server.key /dest/ && chown 1883:1883 /dest/ca.crt /dest/server.crt /dest/server.key && chmod 644 /dest/ca.crt /dest/server.crt && chmod 600 /dest/server.key"

# mosquitto_config — mosquitto.conf, dynamic-security.json (owner 1883)
docker run --rm `
  -v laundry-llm_mosquitto_config:/dest `
  -v "${PWD}/mosquitto/config:/src:ro" `
  alpine sh -c "cp /src/mosquitto.conf /src/dynamic-security.json /dest/ && chown 1883:1883 /dest/dynamic-security.json && chmod 644 /dest/mosquitto.conf && chmod 660 /dest/dynamic-security.json"

# app_certs — ca.crt
docker run --rm `
  -v laundry-llm_app_certs:/dest `
  -v "${PWD}/mosquitto/certs:/src:ro" `
  alpine sh -c "cp /src/ca.crt /dest/ca.crt && chmod 644 /dest/ca.crt"

# app_keys — jwt_private.pem, jwt_public.pem
docker run --rm `
  -v laundry-llm_app_keys:/dest `
  -v "${PWD}/keys:/src:ro" `
  alpine sh -c "cp /src/jwt_private.pem /src/jwt_public.pem /dest/ && chmod 600 /dest/jwt_private.pem && chmod 644 /dest/jwt_public.pem"

# prometheus_config — prometheus.yml
docker run --rm `
  -v laundry-llm_prometheus_config:/dest `
  -v "${PWD}/prometheus:/src:ro" `
  alpine sh -c "cp /src/prometheus.yml /dest/prometheus.yml && chmod 644 /dest/prometheus.yml"
```

Verify each volume:

```powershell
docker run --rm -v laundry-llm_app_certs:/v alpine ls -la /v
docker run --rm -v laundry-llm_app_keys:/v alpine ls -la /v
docker run --rm -v laundry-llm_mosquitto_certs:/v alpine ls -la /v
docker run --rm -v laundry-llm_mosquitto_config:/v alpine ls -la /v
docker run --rm -v laundry-llm_prometheus_config:/v alpine ls -la /v
```

> **Important:** `server.key` and `dynamic-security.json` in Mosquitto volumes must be owned by `1883:1883` (user `mosquitto`), otherwise Mosquitto fails with `Permission denied`. `app_certs`/`app_keys` can be `root` (app runs as root in the image). `prometheus_config` can be `root` (read-only).

> If you skip this step, containers fail with `No such file or directory` (app, emulators), `Unable to load CA certificates` (mosquitto), `Permission denied` (mosquitto, if owner is wrong), or `not a directory` (prometheus, if volume is mounted on a file instead of a directory).

### Step 7. Start the stack

```bash
docker compose up -d --build
docker compose ps
```

Expected: `postgres` — `healthy`, `mosquitto` — `running` (not `Restarting`), `migrate` — `exited (0)`, `app` — `running`, `healthy`, `kiosk` — `running`, `esp32-emulator-w1/w6` — `running`, `prometheus` — `running`, `grafana` — `running`.

> If `migrate` fails with `duplicate key value violates unique constraint "_sqlx_migrations_pkey"`, you have two migration files with the same numeric prefix. Rename one (see Troubleshooting).

### Step 8. Provision `laundry-stats` and `provisioner`

Execute in **PowerShell**:

```powershell
function MOSQ_CTRL {
    docker compose exec mosquitto mosquitto_ctrl -h localhost -p 8883 `
        --cafile /mosquitto/certs/ca.crt --insecure `
        -u admin -P "strongPass123" @args
}

# Main client (events + commands + payment_received, no $CONTROL)
MOSQ_CTRL dynsec createClient laundry-stats "ВАШ_MQTT_PASSWORD"
MOSQ_CTRL dynsec createRole stats-role
MOSQ_CTRL dynsec addRoleACL stats-role subscribePattern 'laundry/+/events' allow
MOSQ_CTRL dynsec addRoleACL stats-role publishClientSend 'laundry/+/events' allow
MOSQ_CTRL dynsec addRoleACL stats-role publishClientSend 'laundry/+/commands' allow
MOSQ_CTRL dynsec addClientRole laundry-stats stats-role

# Provisioner (only $CONTROL)
MOSQ_CTRL dynsec createClient provisioner "ВАШ_MQTT_PROVISIONER_PASSWORD"
MOSQ_CTRL dynsec createRole provisioner-role
MOSQ_CTRL dynsec addRoleACL provisioner-role publishClientSend '$CONTROL/dynamic-security/v1' allow
MOSQ_CTRL dynsec addRoleACL provisioner-role subscribeLiteral '$CONTROL/dynamic-security/v1/response' allow
MOSQ_CTRL dynsec addRoleACL provisioner-role publishClientReceive '$CONTROL/dynamic-security/v1/response' allow
MOSQ_CTRL dynsec addClientRole provisioner provisioner-role
```

> Use **single quotes** in PowerShell for `$CONTROL/...`. In bash, escape as `\$CONTROL/...`.

> `laundry-stats` **must not** have `$CONTROL` rights. Otherwise the plugin disconnects it when policies change. It **must** have `publishClientSend` on `laundry/+/events` — `laundry-stats` publishes `payment_received` (machines have no payment modules, so the terminal is the source of truth for payment).

### Step 9. Create the first administrator

```bash
ADMIN_KEY=$(grep '^ADMIN_REGISTRATION_KEY=' .env | cut -d= -f2-)

curl -X POST http://localhost:8080/auth/register \
  -H 'Content-Type: application/json' \
  -H "X-Admin-Key: $ADMIN_KEY" \
  -d '{"username":"admin","password":"strongPass123","role":"admin"}'
```

### Step 10. Verify login and cookie

```bash
curl -i -c cookies.txt -X POST http://localhost:8080/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"strongPass123"}'
```

Expected headers:

```
Set-Cookie: laundry_session=...; HttpOnly; SameSite=Lax; Path=/
Set-Cookie: csrf_token=...; SameSite=Lax; Path=/
```

Body: `{"ok":true,"expires_in":43200}`.

### Step 11. Create a machine via web UI

Open `http://localhost:8080/machines` and add a machine (e.g. `w1`, `w6`). On `POST /api/machines`:

1. Password (12–15 chars) is generated and encrypted with `SECRET_KEY` (AES-256-GCM).
2. Machine is inserted into `machines` with `mqtt_password_encrypted`, `status = 'free'`.
3. **`provisioner`** publishes `createClient`, `createRole`, two `addRoleACL`, `addClientRole` to `$CONTROL/dynamic-security/v1`, each with `correlationData`, waiting for the reply on `$CONTROL/dynamic-security/v1/response`.
4. Returns the generated MQTT password (shown in the UI and stored encrypted).

If any provisioning step fails, the machine is removed from the DB and the API returns `500`.

> Password is visible in the «Пароль» column of the machines table (decrypted on `GET /api/machines`). It can be copied via the 📋 button. If `SECRET_KEY` is lost, stored passwords cannot be decrypted.

### Step 12. Configure the ESP32 emulators

After creating `w1` and `w6`, copy their passwords from the UI and put them into `.env`:

```env
EMULATOR_MACHINE_PASSWORD_W1=<пароль w1>
EMULATOR_MACHINE_PASSWORD_W6=<пароль w6>
CYCLE_DURATION_SEC=10
```

Then recreate the emulators:

```powershell
docker compose up -d --force-recreate esp32-emulator-w1 esp32-emulator-w6
docker compose logs -f esp32-emulator-w1 esp32-emulator-w6
```

Expected:

```
ESP32 emulator started machine=w1 commands=laundry/w1/commands events=laundry/w1/events
ESP32 emulator started machine=w6 commands=laundry/w6/commands events=laundry/w6/events
```

> Each emulator listens only to its own machine (`MQTT_USERNAME=w1`/`w6`). They do not interfere. To test another machine, change `MQTT_USERNAME`/`MQTT_PASSWORD` in the emulator service or add a third service.

### Step 13. Open the kiosk

Open `http://localhost:8081/kiosk` (not `:8080`). The kiosk shows free machines. The kiosk API is authenticated by `X-Kiosk-Token` (from `frontend/.env`).

> `/kiosk` is **only** on `:8081`. On `:8080`, `/kiosk` is not served — the admin router redirects to `/` (dashboard).

### Step 14. Verify the full cycle (payment → start → events → stats)

1. In the kiosk, click a free machine (`w1` or `w6`). The machine becomes `busy` and the order is `pending`.
2. Click «Оплатить» in the kiosk — an emulator page opens.
3. On the emulator page, click «Оплатить» (or «Отказать»).
   - **«Оплатить»**: `emulator_webhook` marks the order `paid`, publishes `payment_received` (with `order_id`) and `start` (with `order_id`); the emulator publishes `cycle_started`/`cycle_finished` (with `order_id`); the machine becomes `free` on `cycle_finished`. A start-retry is scheduled and closed when `cycle_started` is seen.
   - **«Отказать»**: `emulator_webhook` releases the machine and marks the order `failed`; no `start`, no events.
4. Check logs:
   ```powershell
   docker compose logs app --tail 50 | Select-String "published start|payment_received|start_retry"
   ```
   Expected: `published payment_received`, `published start command`, no `parse failed`.
5. Check the DB:
   ```powershell
   docker compose exec postgres psql -U laundry -d laundry -c "
   SELECT machine_id, event_type, amount_rub, order_id, ts
   FROM machine_events WHERE machine_id IN ('w1','w6')
   ORDER BY received_at DESC LIMIT 10;"
   ```
   Expected: `payment_received`, `cycle_started`, `cycle_finished`, all with the same `order_id` per order.
6. Check the start-retry table:
   ```powershell
   docker compose exec postgres psql -U laundry -d laundry -c "
   SELECT order_id, attempt, status, last_error FROM start_retries ORDER BY updated_at DESC LIMIT 5;"
   ```
   Expected: `status = 'done'` for the completed orders.
7. Check the dashboard (`http://localhost:8080/`): `cycles` for the machine increased by 1, `revenue_rub` increased by the order amount.

### Step 15. Verify everything works

```bash
curl -s http://localhost:8080/health
curl -s http://localhost:8080/readyz

docker compose exec postgres psql -U laundry -d laundry -c "
SELECT parent_table, control, partition_interval, premake, retention, retention_schema
FROM partman.part_config WHERE parent_table = 'public.machine_events';"

docker compose exec postgres psql -U laundry -d laundry -c "
SELECT jobname, schedule, command, active FROM cron.job WHERE jobname = 'partman-maintenance';"

docker compose exec postgres psql -U laundry -d laundry -c "
SELECT status, return_message, start_time FROM cron.job_run_details
WHERE jobid = (SELECT jobid FROM cron.job WHERE jobname = 'partman-maintenance')
ORDER BY start_time DESC LIMIT 5;"

curl -s http://localhost:8080/metrics | grep -E 'axum_http_requests_total|mqtt_connected|start_retry'
```

> `run_maintenance_proc()` is a **procedure**, call it with `CALL partman.run_maintenance_proc();`, not `SELECT`. `cron.job.command` must start with `CALL`, otherwise cron fails with `is a procedure`.

### Step 16. Send a test MQTT event

**Option A: machine credentials** (visible in the UI)

```bash
MQTT_PASS="<password from the «Пароль» column>"

MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd)/mosquitto/certs:/certs" \
  eclipse-mosquitto:2 \
  mosquitto_pub \
    --cafile /certs/ca.crt --insecure \
    -h host.docker.internal -p 8883 \
    -u washer-01 -P "$MQTT_PASS" \
    -t "laundry/washer-01/events" \
    -m '{"type":"cycle_finished","event_id":"550e8400-e29b-41d4-a716-446655440000","machine_id":"washer-01","order_id":"748697b4-6544-4792-8af4-ee734034c1b3","ts":"2026-10-27T12:00:00Z","duration_sec":1800}'
```

> `order_id` is **required** for `cycle_started`, `cycle_finished`, `cycle_failed`, `payment_received`. `heartbeat` does not have `order_id`.

**Option B: dedicated test client** (no machine password needed)

```powershell
MOSQ_CTRL dynsec createClient test-publisher "test-password-123"
MOSQ_CTRL dynsec createRole test-publisher-role
MOSQ_CTRL dynsec addRoleACL test-publisher-role publishClientSend 'laundry/+/events' allow
MOSQ_CTRL dynsec addClientRole test-publisher test-publisher-role
```

Send the event:

```bash
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd)/mosquitto/certs:/certs" \
  eclipse-mosquitto:2 \
  mosquitto_pub \
    --cafile /certs/ca.crt --insecure \
    -h host.docker.internal -p 8883 \
    -u test-publisher -P "test-password-123" \
    -t "laundry/washer-01/events" \
    -m '{"type":"cycle_finished","event_id":"550e8400-e29b-41d4-a716-446655440000","machine_id":"washer-01","order_id":"748697b4-6544-4792-8af4-ee734034c1b3","ts":"2026-10-27T12:00:00Z","duration_sec":1800}'
```

`machine_id` must exist in `machines`. If missing:

```bash
docker compose exec postgres psql -U laundry -d laundry -c "INSERT INTO machines (id, kind, location) VALUES ('washer-01', 'washer', 'test') ON CONFLICT (id) DO NOTHING;"
```

Check the DB:

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
SELECT machine_id, event_type, ts, duration_sec, order_id
FROM machine_events ORDER BY ts DESC LIMIT 5;"
```

Remove the test client:

```powershell
MOSQ_CTRL dynsec deleteClient test-publisher
MOSQ_CTRL dynsec deleteRole test-publisher-role
```

### Step 17. Verify ACL isolation

```bash
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd)/mosquitto/certs:/certs" \
  eclipse-mosquitto:2 \
  mosquitto_pub \
    --cafile /certs/ca.crt --insecure \
    -h host.docker.internal -p 8883 \
    -u washer-01 -P "$MQTT_PASS" \
    -t "laundry/dryer-01/events" \
    -m '{"type":"heartbeat","machine_id":"dryer-01","ts":"2026-10-27T12:00:00Z"}'
```

The broker rejects the publish. The event does **not** appear in the DB.

## Web interface

### Admin SPA (`:8080`)

`http://localhost:8080/` — Vue 3 SPA (served by axum from `dist`).

- `/login` — login form (sets httpOnly cookie).
- `/` — dashboard with daily cycles chart.
- `/machines` — machine directory:
  - **Add** a machine: generates MQTT password, encrypts it, provisions MQTT user/role/ACL, returns the password.
  - **Password column**: decrypted password, with a 📋 copy button.
  - **Edit** kind and location.
  - **Archive** / **Restore** — hides a machine without deleting history.
  - **Delete** — only if no history.
  - Toggle «Show archived».

### Kiosk SPA (`:8081`)

`http://localhost:8081/kiosk` — Vue 3 module (`frontend/src/kiosk/`), served by Nginx from `dist-kiosk`.

- **Machines step**: list of machines with `status` (`free`/`busy`), updated by polling every 5 seconds while on this step. Busy machines are disabled.
- **Payment step**: shows machine and amount; «Оплатить» creates the order; «Отменить» cancels the order and releases the machine.
- **Processing step** (when the network is slow): «Производится оплата… Не закрывайте экран», with a 60-second timeout. On timeout — explicit «Не удалось подтвердить оплату. Проверьте позже или обратитесь к администратору», machine stays `busy`, order stays `paid` for manual review.
- **Result step**:
  - `pending` — link to the emulator page + «Отменить заказ».
  - `paid` — «Загрузите бельё…» + «Готово».
  - `failed` — «Оплата не прошла» + auto-redirect to machines after 3 seconds + «Вернуться сейчас».

**Token setup (required):**

The kiosk token must be present in **two places** and the values must match:

1. **Root `.env`** — for the backend (`AppState.kiosk_token`): `KIOSK_TOKEN=<long-random-string>`.
2. **`frontend/.env`** — for the frontend (Vite embeds it at build time): `VITE_KIOSK_TOKEN=<long-random-string>`.

Vite only exposes variables prefixed with `VITE_`, so `KIOSK_TOKEN` from the root `.env` is **not** visible to the frontend.

### Development mode

**Admin frontend (Vite dev server with HMR):**

```bash
# Terminal 1: backend
cargo run

# Terminal 2: admin frontend
cd frontend
npm install
npm run dev
# http://localhost:5173 — Vite proxies API to :8080
```

> **Note:** `cargo run` expects `WEB_DIST_DIR` to point to a built admin SPA. For local dev without Docker, set `WEB_DIST_DIR=./frontend/dist` in `.env` and run `npm run build` in `frontend/` once, or use `docker compose up -d --build app` instead.

**Kiosk frontend (separate Vite config):**

```bash
cd frontend
npx vite --config vite.kiosk.config.js
# http://localhost:5174 — kiosk SPA, proxies /api/kiosk to :8080
```

> The kiosk is a separate Vite entry (`kiosk.html` + `src/kiosk/main.js`). It is **not** served by the admin `vite.config.js`.

## Events

`machine_events` stores five event types. The `type` field in the JSON payload must exactly match one of these values (typos like `payment_recieved` are rejected with `unknown variant`).

| Type | Required fields | Affects `cycles` | Affects `revenue_rub` | Updates `machine_last_seen` | Releases machine |
|---|---|---|---|---|---|
| `cycle_started` | `machine_id`, `order_id`, `ts`, optional `program_code` | no | no | yes | no |
| `cycle_finished` | `machine_id`, `order_id`, `ts`, `duration_sec` | **yes** | no | yes | **yes** |
| `cycle_failed` | `machine_id`, `order_id`, `ts`, `reason` | no | no | yes | **yes** |
| `payment_received` | `machine_id`, `order_id`, `ts`, `amount_rub` | no | **yes** | yes | no |
| `heartbeat` | `machine_id`, `ts` | no | no | yes | no |

`order_id` is **required** for all order-related events (`cycle_started`, `cycle_finished`, `cycle_failed`, `payment_received`) and **absent** for `heartbeat`. Missing `order_id` in an order-related event causes a parse error (`missing field 'order_id'`) and the event is rejected — this is intentional, as it prevents linking cycles to the wrong order.

`event_id` is optional; if omitted, the server generates a UUID v4. If provided, `(event_id, ts)` is used for idempotency (`ON CONFLICT DO NOTHING`). For `payment_received`, `laundry-stats` uses a deterministic UUID v5 from `order.id` so repeated webhooks do not create duplicates.

`ts` is validated: not more than **1 hour in the future**, not older than **30 days**.

## Payment (emulator)

The kiosk uses an **emulator** of a payment provider (no real acquiring). Flow:

1. `POST /api/kiosk/order` → order `pending`, `payment_id = emu-<uuid>`, `qr_url = /emulator/pay/<payment_id>`.
2. Kiosk opens the emulator page (`/emulator/pay/{payment_id}`).
3. On «Оплатить»: `POST /emulator/webhook` with `status: "paid"` → `mark_order_paid_by_payment_id` → publish `payment_received` (with `order_id`, event_id = UUID v5 from order.id) and `start` (with `order_id`) → schedule start-retry → emulator publishes `cycle_started`/`cycle_finished` (with `order_id`).
4. On «Отказать»: `POST /emulator/webhook` with `status: "failed"` → `release_machine` + `mark_order_failed` → no `start`, no events.

The emulator page calls `window.close()` after the webhook, so the tab opened via `target="_blank"` closes itself. The emulator page is served from `src/templates/emulator_pay.html` (via `include_str!`), so JS is not affected by Rust `format!` escaping.

## Day-to-day operations

```bash
# Update
git pull
docker compose up -d --build

# Rebuild only app (Rust + admin SPA)
docker compose up -d --build app

# Rebuild only kiosk (kiosk SPA)
docker compose build --no-cache kiosk
docker compose up -d --force-recreate kiosk

# Logs
docker compose logs -f app
docker compose logs -f kiosk
docker compose logs -f mosquitto
docker compose logs -f postgres

# Stop (data preserved)
docker compose down

# Stop and remove volume
docker compose down -v
```

### Rotate JWT keys

```bash
"$OPENSSL" genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out keys/jwt_private.pem
"$OPENSSL" rsa -in keys/jwt_private.pem -pubout -out keys/jwt_public.pem

# Re-fill app_keys volume (PowerShell)
docker run --rm `
  -v laundry-llm_app_keys:/dest `
  -v "${PWD}/keys:/src:ro" `
  alpine sh -c "cp /src/jwt_private.pem /src/jwt_public.pem /dest/ && chmod 600 /dest/jwt_private.pem && chmod 644 /dest/jwt_public.pem"

docker compose restart app
```

Old tokens become invalid — all users must log in again.

### Rotate a machine's MQTT password

```powershell
MOSQ_CTRL dynsec setClientPassword w6 "new-password"
```

Then update `machines.mqtt_password_encrypted` in the DB manually (or add a dedicated endpoint), and update `EMULATOR_MACHINE_PASSWORD_W6` in `.env`, then `docker compose up -d --force-recreate esp32-emulator-w6`.

### Rotate the `provisioner` password

```powershell
MOSQ_CTRL dynsec setClientPassword provisioner "new-provisioner-password"
```

Then update `MQTT_PROVISIONER_PASSWORD` in `.env` and restart `app`.

### Rotate `SECRET_KEY`

`SECRET_KEY` encrypts machine passwords in the DB. Rotating it **invalidates all stored passwords**. For local development, it's safe to rotate and re-create machines.

### Partition retention and archive

`machine_events` is partitioned monthly. `pg_partman` retention is set to `6 months` with `retention_schema = 'archive'`: partitions older than 6 months are detached from the parent table and moved to the `archive` schema instead of being dropped. This keeps the active table small while preserving history.

- **Schema ownership:** `archive` must be owned by the same role that owns the partitions (`laundry`). Otherwise `run_maintenance_proc()` fails (pg_partman 5.5.0+, CVE-2026-61821).
- **Indexes:** `retention_keep_index = false` — archive tables have no indexes, saving space and speeding up moves.
- **Cleanup:** the archive is not cleaned automatically. Dump and drop old archive tables on a schedule (e.g. monthly) to avoid filling the disk.
- **Monitoring:** check `pg_total_relation_size` of `archive` tables and alert if growth is not matched by cleanup.

```bash
# Dump archive
docker compose exec -T postgres pg_dump -U laundry -d laundry \
  --schema=archive --format=custom > archive_$(date +%Y%m%d).dump

# Drop archive tables older than a cutoff (example: before 2025-01)
docker compose exec -T postgres psql -U laundry -d laundry <<'SQL'
DO $$
DECLARE t text;
BEGIN
  FOR t IN SELECT tablename FROM pg_tables
           WHERE schemaname = 'archive' AND tablename < 'machine_events_p2025_01'
  LOOP
    EXECUTE format('DROP TABLE archive.%I', t);
  END LOOP;
END $$;
SQL
```

### Clean `start_retries`

Old rows are harmless but can accumulate. Delete closed ones:

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
DELETE FROM start_retries WHERE status != 'pending' AND updated_at < now() - interval '30 days';"
```

### Review stuck retries

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
SELECT order_id, machine_id, attempt, last_error, updated_at
FROM start_retries WHERE status = 'exhausted' ORDER BY updated_at DESC;"
```

For each row, check `orders.status`, `machine_events` for this `order_id`, and decide: retry `start` manually, refund, or cancel.

## Moving to another host (test stand, new installation)

All persistent data lives in named volumes. Moving the stack is a matter of exporting/importing volumes, not copying project files.

### 1. Export volumes (on the source host)

```bash
docker compose down
mkdir -p backup

for vol in \
  laundry-llm_postgres_data \
  laundry-llm_app_certs \
  laundry-llm_app_keys \
  laundry-llm_mosquitto_certs \
  laundry-llm_mosquitto_config \
  laundry-llm_prometheus_config \
  laundry-llm_prometheus_data \
  laundry-llm_grafana_data
do
  echo "Exporting $vol..."
  docker run --rm \
    -v "$vol":/src:ro \
    -v "$(pwd)/backup:/backup" \
    alpine tar czf "/backup/${vol}.tar.gz" -C /src .
done
```

### 2. Copy `docker-compose.yml`, `.env`, `backup/` to the new host

```bash
scp docker-compose.yml .env user@test-stand:/path/to/laundry/
scp backup/*.tar.gz user@test-stand:/path/to/laundry/backup/
```

Do **not** copy `mosquitto/`, `keys/`, `prometheus/` — their contents are in the volumes.

### 3. Import volumes (on the new host)

```bash
cd /path/to/laundry

for vol in \
  laundry-llm_postgres_data \
  laundry-llm_app_certs \
  laundry-llm_app_keys \
  laundry-llm_mosquitto_certs \
  laundry-llm_mosquitto_config \
  laundry-llm_prometheus_config \
  laundry-llm_prometheus_data \
  laundry-llm_grafana_data
do
  echo "Importing $vol..."
  docker volume create "$vol"
  docker run --rm \
    -v "$vol":/dest \
    -v "$(pwd)/backup:/backup:ro" \
    alpine sh -c "tar xzf /backup/${vol}.tar.gz -C /dest"
done
```

> **Important:** volume names must match what Compose creates on the new host. Set `COMPOSE_PROJECT_NAME=laundry-llm` in `.env` on both hosts, or keep the project directory name the same (`Laundry-LLM`). Otherwise Compose creates `laundry-test_app_certs` etc., and the imported `laundry-llm_*` volumes are orphans.

> **Important:** after import, re-check ownership of Mosquitto files (`1883:1883` for `server.key` and `dynamic-security.json`), otherwise Mosquitto fails with `Permission denied`.

### 4. Start

```bash
docker compose up -d --build
docker compose ps
docker compose logs app --tail 30 | grep -E "MQTT|connect"
```

## Monitoring

Metrics are exposed by the app on `http://localhost:8080/metrics` (Prometheus format, via `axum-prometheus` + `metrics`).

### Quick check (no Prometheus needed)

```bash
curl -s http://localhost:8080/metrics | grep -E 'axum_http|mqtt_connected|start_retry'
```

### Prometheus + Grafana (bundled)

`docker-compose.yml` includes two optional services:

- **Prometheus** — `http://localhost:9090`, scrapes `app:8080/metrics` every 15 s, retains 30 days.
- **Grafana** — `http://localhost:3000` (admin/admin by default — change for production), pre-wired to Prometheus.

Start them:

```bash
docker compose up -d prometheus grafana
```

Check that the target is UP: `http://localhost:9090/targets` → `laundry-stats` should be `UP`.

Add Prometheus as a data source in Grafana (`http://prometheus:9090`), then import a dashboard or build one from the metrics below.

> `prometheus_config` is a named volume mounted at `/etc/prometheus` (directory, **not** a file). Do not mount it at `/etc/prometheus/prometheus.yml` — Docker fails with `not a directory`. Fill the volume with `prometheus.yml` (Step 0.5).

### Metrics

| Metric | Type | Description |
|---|---|---|
| `axum_http_requests_total` | counter | HTTP requests |
| `axum_http_requests_duration_seconds` | histogram | HTTP latency |
| `axum_http_requests_pending` | gauge | In-flight requests |
| `mqtt_messages_received_total` | counter | Incoming MQTT messages |
| `mqtt_messages_parsed_total` | counter | Parsed JSON |
| `mqtt_parse_errors_total` | counter | JSON parse errors |
| `mqtt_events_rejected_total` | counter | Rejected by `validate()` |
| `mqtt_events_valid_total` | counter | Passed validation |
| `mqtt_connected` | gauge | 1 = connected |
| `mqtt_connection_errors_total` | counter | Connection errors |
| `db_insert_total` | counter | Successful inserts |
| `db_insert_errors_total` | counter | Insert errors |
| `db_insert_duration_seconds` | histogram | Insert latency |
| `db_upsert_last_seen_errors_total` | counter | `machine_last_seen` errors |
| `start_retry_published_total` | counter | `start` re-published by the retry worker |
| `start_retry_done_total` | counter | Retries closed because `cycle_started` appeared |
| `start_retry_errors_total` | counter | Retry worker errors (check DB / MQTT ACL) |

### Suggested alerts

```yaml
groups:
  - name: laundry
    rules:
      - alert: StartRetryErrors
        expr: increase(start_retry_errors_total[5m]) > 0
        for: 5m
        labels: { severity: warning }
        annotations:
          summary: "start_retry worker has errors"

      - alert: StartRetryStuck
        expr: increase(start_retry_published_total[1h]) > 0
              and increase(start_retry_done_total[1h]) == 0
        for: 30m
        labels: { severity: critical }
        annotations:
          summary: "orders paid but machines never start"

      - alert: PartmanMaintenanceStale
        expr: time() - last_successful_partman_run_seconds > 90000   # 25h
        for: 5m
        labels: { severity: warning }
        annotations:
          summary: "pg_cron partman-maintenance did not run in 25h"
```

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `app` panics: `SECRET_KEY must be 32 bytes` | `SECRET_KEY` decodes to ≠32 bytes | Generate with `openssl rand -base64 32` (44 chars, ends with `=`) |
| `app` exits: `ADMIN_REGISTRATION_KEY must be set` | `.env` missing `ADMIN_REGISTRATION_KEY` | Generate with `openssl rand -base64 48`, add to `.env`, `docker compose up -d app` |
| `invalid RSA private key` | Key is not PEM/PKCS#8 | Regenerate (Step 5) |
| `migrate` → `schema "partman" does not exist` | Migration order broken | `20261018_*` must run first; reset with `docker compose down -v` |
| `migrate` → `Unable to find given parent table` | `machine_events` not created before `create_parent()` | `init_partitioned_events` must have a **lower version** than `register_partman` |
| `migrate` → `migration 20261025 was previously applied but has been modified` | An already-applied migration file was edited | Do not edit applied migrations; create a new one with a higher version. For local dev: `docker compose down -v` |
| `migrate` → `duplicate key value violates unique constraint "_sqlx_migrations_pkey"` | Two migration files with the same numeric prefix | Rename one to a free version (`Get-ChildItem migrations | Group-Object { $_.Name.Split('_')[0] } | Where-Object Count -gt 1`) |
| `migrate` → `MQTT_USERNAME must be set` | `Config::from_env()` called before `migrate` check | Move the `if args[1] == "migrate"` block before `Config::from_env()` |
| `mosquitto_ctrl dynsec init` → `Empty password` | Interactive prompt lost input | Pass password as an argument (Step 6.1) |
| `mosquitto_ctrl dynsec init` → `File exists` | File already present | Remove `dynamic-security.json` or skip `init` |
| `mosquitto_ctrl` → `Not authorized` | `dynamic-security.json` not writable, or conflicting directives | Recreate via `docker run --user mosquitto` (Step 6.1); remove `password_file`/`acl_file`/`per_listener_settings`; ensure owner `1883:1883` |
| ACL shows `\/dynamic-security/...` | Shell expanded `$CONTROL` | Use **single quotes** in PowerShell, `\$CONTROL` in bash (Step 8) |
| `app` → `NotAuthorized` on connect | Wrong `MQTT_USERNAME` or missing ACL | Set `MQTT_USERNAME=laundry-stats`; check `stats-role` |
| `app` → `ConnectionAborted` during machine creation | `laundry-stats` had `$CONTROL` rights, plugin disconnected it | Remove `$CONTROL` from `stats-role`; use `provisioner` (Step 8) |
| `POST /api/machines` → `timeout` | `provisioner` not receiving reply | Ensure `provisioner-role` has `subscribeLiteral` + `publishClientReceive` on `$CONTROL/.../response`; ensure `prov_tx` in `AppState` is the same channel as in `provisioner_loop` |
| `POST /api/machines` → `Client already exists` | Leftover from previous timeout | `MOSQ_CTRL dynsec deleteClient <id>`, `MOSQ_CTRL dynsec deleteRole role-<id>` |
| `POST /api/machines` → `ACL with this topic already exists` | Leftover ACL from previous attempt (provisioning not idempotent for `addRoleACL`) | `MOSQ_CTRL dynsec deleteClient <id>`, `MOSQ_CTRL dynsec deleteRole role-<id>`, then retry. Long-term: handle `ACL with this topic already exists` as success in the provisioner. |
| `POST /api/machines` → `net::ERR_EMPTY_RESPONSE` | Panic in handler (often `SECRET_KEY` or missing column) | Check `docker compose logs app` for `panicked at`; fix the cause |
| Password column shows `—` for new machines | `mqtt_password` not returned by `GET /api/machines`, or template missing `<td>` | Check DevTools → Network → Response for `mqtt_password`; check `MachinesView.vue` has `<td>` for password |
| Kiosk shows `/login?redirect=/` on `:8081/kiosk` | `kiosk.html` references admin `main.js` (or Nginx serves `index.html`) | In `frontend/kiosk.html`, use `<script src="/src/kiosk/main.js">`; in `nginx.kiosk.conf`, `index kiosk.html` and `try_files ... /kiosk.html`; `Dockerfile.kiosk` must `COPY --from=builder /web/dist-kiosk` |
| Kiosk shows `Welcome to nginx` | `dist-kiosk` not copied | `Dockerfile.kiosk` must `COPY --from=builder /web/dist-kiosk /usr/share/nginx/html`; rebuild `--no-cache kiosk` |
| Kiosk click on free machine does nothing | `GET /api/kiosk/machines` has no `status`, or `@select` not wired | `kiosk.rs list_machines` must return `status`; `KioskApp.vue` must `@select="chooseMachine"`; `useKiosk.chooseMachine` must set `step = 'payment'` |
| Machine stays `busy` after cycle | `cycle_finished` not inserted, or `insert_event` not releasing | `insert_event` must `UPDATE machines SET status = 'free' WHERE id = $1 AND status = 'busy'` on `cycle_finished`/`cycle_failed`; kiosk polls machines every 5s |
| Machine stays `busy`, `machine_events` empty, emulator logs show no cycle | Emulator is configured for a different `MQTT_USERNAME` | Set `MQTT_USERNAME` in the emulator service to the machine you test, copy its password, `docker compose up -d --force-recreate esp32-emulator-*` |
| `mqtt` → `parse failed error=UUID parsing failed: found 'p' at 0` | `payment_received` published with `event_id: "payment-..."` (string) | Use `Uuid::new_v5(&Uuid::NAMESPACE_OID, order.id.to_string().as_bytes()).to_string()` |
| `mqtt` → `parse failed error=missing field 'order_id'` | Event (`cycle_started`/`cycle_finished`/`cycle_failed`/`payment_received`) published without `order_id` | Include `order_id` in the payload. `start` carries it; emulator/ESP32 must preserve and echo it. |
| `start_retry` → `mismatched types; Rust type i64 (as SQL type INT8) is not compatible with SQL type INT4` | `SELECT 1` decoded as `i64` | Use `(i32,)` or `SELECT EXISTS(...)` → `bool` in `order_has_cycle_started` |
| `start_retry_errors_total` grows, `start_retry_done_total` / `start_retry_published_total` stay 0 | Retry worker fails before publishing (DB / ACL / types) | Check `docker compose logs app | Select-String "start_retry"`; verify `machine_events.order_id` exists (`\d machine_events`), `start_retries` exists, `stats-role` has `publishClientSend` on `laundry/+/commands` |
| `start_retries` row stays `pending` with `attempt >= 3` | Machine never published `cycle_started`; retry exhausted | Check emulator/ESP32 logs; verify `start` payload has `order_id`; re-publish `start` manually or refund |
| `mosquitto_pub` → `Bad file descriptor` | Git Bash + Docker stdio | Use PowerShell for `docker run` |
| `docker compose exec` hangs | Git Bash MinTTY TTY | Use PowerShell |
| Git Bash: `CreateProcessW failed ... errno 13` | Git Bash cannot spawn `bash.exe` (MinTTY/antivirus) | Run `docker run` / `docker compose exec` in **PowerShell** |
| `docker compose build` → `invalid hostPort: 127.0.0.1` | Port string missing container port or quotes (`- 127.0.0.1:${MQTT_PORT:-8883}`) | Use `"127.0.0.1:${MQTT_PORT:-8883}:8883"` (three parts, quotes) |
| `docker compose up` → `not a directory: ... /etc/prometheus/prometheus.yml` | Named volume mounted on a **file** | Mount on directory: `prometheus_config:/etc/prometheus:ro`, fill volume with `prometheus.yml` |
| `app` → `Error: No such file or directory (os error 2)` | `app_certs` or `app_keys` volume empty | Fill volumes (Step 0.5); check `docker compose run --rm --entrypoint sh app -c "ls -la /app/certs/ /app/keys/"` |
| `app` → `failed to read /app/keys/jwt_private.pem` | `app_keys` volume empty | Fill `app_keys` (Step 0.5) |
| `mosquitto` → `Unable to load CA certificates` | `mosquitto_certs` volume empty | Fill `mosquitto_certs` (Step 0.5) |
| `mosquitto` → `Unable to load server key file ... Permission denied` | `server.key` in volume owned by `root`, Mosquitto runs as `1883` | `chown 1883:1883 server.key` (and `dynamic-security.json`), `chmod 600 server.key` |
| `mosquitto` → `Restarting`, `app` → `failed to lookup address information: Name or service not known` | Mosquitto not running (crashed), so Docker DNS cannot resolve `mosquitto` | Fix Mosquitto (check `docker compose logs mosquitto`); once it is `Up`, `app` reconnects |
| `app` → `mqtt error, reconnecting in 5s` after Mosquitto restart | Normal reconnect | Wait; check `mqtt_connected 1` in `/metrics` |
| `/readyz` → 503 | `pg_cron` did not run maintenance | Check `cron.job`, `cron.job_run_details`, Postgres logs |
| `cron.job` → `is a procedure` | `cron.job.command` starts with `SELECT` instead of `CALL` | `UPDATE cron.job SET command = 'CALL partman.run_maintenance_proc();' WHERE jobname = 'partman-maintenance';` |
| `cron.job_run_details` empty | Job never ran (created recently, schedule is daily at 03:00) or `pg_cron` not loaded | Temporarily set `* * * * *`, wait 2 min, check; verify `SHOW shared_preload_libraries;` contains `pg_cron` |
| `partman.part_config` shows `retention_keep_index = t`, `retention_schema` empty | `archive_retention` migration not applied (file not in image, or `UPDATE 0`) | Ensure `migrations/2026110603_archive_retention.sql` exists, `docker compose build --no-cache migrate`, `docker compose run --rm migrate`; check `_sqlx_migrations` |
| `insert_event` → FK violation | Machine not in `machines` | Add via web UI or SQL |
| `revenue_rub` = 0 | No `payment_received` events | `laundry-stats` publishes `payment_received` on `paid` (Step 8 ACL: `publishClientSend` on `laundry/+/events` for `stats-role`) |
| `unknown variant` in `type` | Typo (e.g. `payment_recieved`) | Use exact enum names: `cycle_started`, `cycle_finished`, `cycle_failed`, `payment_received`, `heartbeat` |
| Prometheus target `DOWN` | `app` not in the same Docker network, or wrong service name in `prometheus.yml` | Use `app:8080` (service name + internal port), not `localhost:8080` |
| `metrics` counters missing in `/metrics` | `metrics` crate version mismatch between `axum-prometheus` and your `Cargo.toml` | `cargo tree -i metrics` — must show a single version; align `Cargo.toml` |
| `metrics::counter(...)` → `expected function, found macro` | Missing `!` | Use `metrics::counter!(...)` |

## Project structure

```
.
├── Cargo.toml
├── Dockerfile                 # Rust app + admin SPA (dist), includes curl for healthcheck
├── Dockerfile.postgres        # PostgreSQL + pg_cron + pg_partman
├── Dockerfile.mosquitto       # Mosquitto + config (Dynamic Security)
├── Dockerfile.kiosk           # Nginx + kiosk SPA (dist-kiosk)
├── docker-compose.yml         # postgres, mosquitto, migrate, app, kiosk, esp32-emulator-w1/w6, prometheus, grafana
├── .env.example
├── README.md
├── keys/                      # RSA keys (source for app_keys volume; do not commit)
├── mosquitto/
│   ├── config/                # source for mosquitto_config volume
│   │   ├── mosquitto.conf
│   │   └── dynamic-security.json
│   └── certs/                 # source for mosquitto_certs / app_certs volumes
├── prometheus/
│   └── prometheus.yml         # source for prometheus_config volume
├── migrations/
│   ├── ..._init_partitioned_events.sql
│   ├── ..._register_partman.sql
│   ├── ..._machine_events_order_id.sql
│   ├── ..._start_retries.sql
│   └── ..._archive_retention.sql
├── src/
│   ├── main.rs                # spawns mqtt, provisioner, start_retry, http
│   ├── db.rs                  # Db, insert_event (with order_id), start_retries methods
│   ├── models.rs              # MachineEvent (order_id required), EventRow
│   ├── mqtt.rs                # MQTT listener + provisioner loop
│   ├── start_retry.rs         # background retry worker (30s / 2m / 10m, then exhausted)
│   ├── kiosk.rs               # kiosk API + emulator endpoints
│   ├── http.rs                # admin API, auth, /metrics
│   ├── stats.rs               # aggregates
│   ├── auth.rs                # JWT RS256
│   ├── config.rs
│   ├── error.rs
│   └── templates/
│       └── emulator_pay.html  # emulator page (include_str!)
├── emulator/
│   └── src/
│       ├── main.rs            # ESP32 emulator (preserves order_id, ignores duplicate start)
│       └── templates/
│           └── emulator_pay.html
└── frontend/
    ├── src/
    │   ├── admin/             # admin SPA
    │   └── kiosk/             # kiosk SPA
    ├── kiosk.html
    └── vite.kiosk.config.js
```
# Laundry Kiosk / Laundry-LLM

Инфраструктура самообслуживания прачечной: управление машинами по MQTT (TLS + Dynamic Security), оплата картой и наличными, фискализация МодульКасса, админ-панель и мониторинг состяний, киоск для клиенов.

## Введение

Фронтенды проекта — это два SPA-приложения (Vue 3 + Vite): админ-панель (`reka-ui`) и киоск. Бэкенд — монолит на Rust (`app`: `axum`, `sqlx`, `tokio`, `rumqttc`) и три микросервиса для работы с оборудованием: `card-service` (банковский терминал), `cashcode-service` (купюроприёмник) и `printer-service` (печать чеков). Есть отдельный сервис - эмулятор стирльной или сушильной машины на ESP32

## Архитектура

```text
Клиенты и прокси:
┌───────────────┐  HTTP :8080  ┌────────────────┐    /api /auth /stats       ┌────────────────────────────┐
│ Admin browser │ ───────────► │ admin (nginx)  │ ─────────────────────────► │ app (Rust, axum) :8080     │
└───────────────┘              └────────────────┘                            │ HTTP API · MQTT listener   │
                                                                             │ provisioner · start_retry  │
┌───────────────┐  HTTP :8081  ┌────────────────┐         /api/kiosk         │ cash/card handlers         │
│ Kiosk browser │ ───────────► │ kiosk (nginx)  │ ─────────────────────────► │ fiscal worker              │
└───────────────┘              └────────────────┘                            │ MAX monitors (max_inform)  │
                                                                             └─────────────┬──────────────┘
```

```text
Бэкенд, микросервисы, MQTT и мониторинг:
                                    ┌──────────────────────────────┐
                                    │ app (Rust, axum)             │
                                    │ fiscal worker (ModulKassa)   │
                                    └──────────────┬───────────────┘
         ┌────────────────────┬────────────────────┼────────────────────┬────────────────────┐
         │ SQLx               │ HTTP               │ HTTP               │ HTTP               │ MQTT/TLS :8883
         │                    │                    │                    │                    │
         ▼                    ▼                    ▼                    ▼                    ▼
┌──────────────────┐ ┌──────────────────┐ ┌──────────────────┐ ┌──────────────────┐ ┌──────────────────┐
│ PostgreSQL       │ │ card-service     │ │ cashcode-service │ │ printer-service  │ │ mosquitto        │
│ + pg_cron        │ │ :3002            │ │ :3000            │ │ :3001            │ │ Dynamic Security │
│ + pg_partman     │ └──────────────────┘ └──────────────────┘ └──────────────────┘ │ + TLS            │
│ + archive        │                                                                └────────┬─────────┘
└─────────▲────────┘                                                                         │ MQTT/TLS
          │ SQL                                                                              ▼
┌─────────┴──────────┐                                                           ┌──────────────────────────┐
│ migrate (one-shot) │                                                           │ ESP32 / эмулятор машины  │
└────────────────────┘                                                           │ laundry/{id}/commands    │
                                                                                  │ laundry/{id}/events      │
                                                                                  └──────────────────────────┘

[app /metrics] ──scrape──► [Prometheus :9090] ──query──► [Grafana :3000]
```

- **Браузеры** ходят только в свои nginx: админка (`:8080`) — `/api /auth /stats /emulator /metrics`, киоск (`:8081`) — `/api/kiosk`; оба проксируют запросы в `app:8080`.
- **`app`** — монолит: HTTP API (JWT RS256, CSRF, `X-Kiosk-Token`), MQTT-листенер и провижининг (`laundry-stats` и отдельный `provisioner` для `$CONTROL`), воркеры `start_retry`, `cash_handler`, `card_handler`, фискальный воркер (клиент МодульКассы внутри `app`) и MAX-мониторы.
- **`mosquitto`** — MQTT/TLS с Dynamic Security: машина публикует `laundry/{id}/events` и подписывается на `laundry/{id}/commands`; `app` слушает `laundry/+/events` и отправляет команды/события оплаты.
- **Микросервисы** — отдельные контейнеры: `card-service` (банковский терминал, `:3002`), `cashcode-service` (купюроприёмник, `:3000`), `printer-service` (печать чеков, `:3001`).
- **`max_inform`** — уведомления в MAX (`MaxClient`, `src/max_client.rs`, HTTPS `platform-api2.max.ru`): мониторы машин (онлайн в Mosquitto) и сервисов (`card`, `cash`, `printer`) раз в `MONITOR_INTERVAL_SECS` присылают алерты о недоступности/восстановлении; также приходят уведомления о запуске/завершении программы стирки (события MQTT `cycle_started` / `cycle_finished` / `cycle_failed`); только оповещают, ничего не перезапускают.
- **PostgreSQL** — машины, заказы, программы/прайс и партиционированная `machine_events` (`pg_cron` + `pg_partman`, партиции старше 6 мес. — в схему `archive`); миграции выполняет one-shot контейнер `migrate`.

## Возможности

### Киоск

- Пошаговый сценарий: выбор машины → программа → длительность → способ оплаты → результат.
- Показывает только машины с активным подключением к MQTT-брокеру, статусы «свободна/занята» обновляются каждые 5 с.
- Проверка доступности оплаты отдельно для карты и наличных (контейнер, оборудование, занятость/идущая оплата, ошибки) с понятными причинами и блокировкой кнопки.
- 9 языков интерфейса: `ru` (по умолчанию), `en`, `de`, `zh`, `ja`, `kk`, `tg`, `uz`, `tr`; выбранный язык сохраняется в браузере.
- Документы «Правила» и «Оферта» во всплывающем окне с прокруткой (на всех языках) и реквизиты компании из настроек.
- Оплата картой: запуск на терминале, ожидание с таймером, обработка отказа/ошибки/недоступности терминала, отдельное состояние «оплачено, но не запущено», автозакрытие ошибок.
- Оплата наличными: приём купюр с прогрессом и таймером, только один активный cash-заказ, очистка зависших заказов по TTL.
- Результат: статус заказа, фискальный QR-код, печать чека, автозакрытие экрана.

### Оплата и фискализация

- `card-service` — работа с банковским терминалом по serial (порт/скорость настраиваются), переподключение с backoff, статусы `connected`, `busy`, `payment_in_progress`, `reconnecting`.
- `cashcode-service` — приём наличных через купюроприёмник (`/api/status`, `/api/enable`, `/api/disable`, `/api/return`, `/api/reset`); `app` опрашивает его каждые 1.5 с. **⚠️ Важно: сервис `cashcode` сам не восстанавливается после ошибки/зависания — контейнер `cashcode` нужно перезапускать из админки («Сервисы» → «Купюроприёмник» → «Перезагрузить»).**
- МодульКасса — фоновый воркер фискализации: создание и проверка чеков, статусы `fiscal_status`, попытки/ошибки, фискальный QR; печать через `printer-service`; опция печати при сбое фискализации (`ALLOW_PRINT_ON_FISCAL_FAIL`).
- Эмулятор оплаты `/emulator/pay/{payment_id}` и `/emulator/webhook` для проверки карточного сценария без терминала.
- Запуск машины после оплаты: события `payment_received` и команда `start`; при ошибке MQTT/недоступности машины — `start_retry` (30 с / 2 мин / 10 мин) и статус `exhausted` после 3 попыток.
- Если терминал недоступен, card-заказ остаётся `pending` (оплата могла пройти) до действий пользователя; при отказе терминала заказ `failed`, машина освобождается.

### Машины и MQTT

- Реестр машин: создание/редактирование/удаление, архив и восстановление, ручное освобождение зависшей `busy`-машины.
- Автоматический провижининг MQTT-клиента при создании машины (Dynamic Security: пользователь, роль, ACL через отдельный `provisioner`); пароль хранится в БД зашифрованным AES-256-GCM (`SECRET_KEY`).
- TLS MQTT (`MQTT_PORT`, по умолчанию 8883): подписка на `laundry/+/events`, команды в `laundry/{id}/commands`.
- События `cycle_started`, `cycle_finished`, `cycle_failed`: идемпотентная запись в партиционированную `machine_events`, обновление `machine_last_seen`, освобождение машины по завершении цикла.
- Столбец «Связь» в админке: онлайн/офлайн по данным Mosquitto `listClients` (адрес/ошибка), автоопрос каждые 10 с; киоск скрывает машины без подключения.
- Эмулятор ESP32 (`emulator/`, контейнеры `esp32-emulator-1/2`) для проверки полного цикла без железа.

### Админ-панель

- Дашборд: циклы, минуты, выручка, график по дням и машинам, статистика по программам и длительностям, фильтр по датам и машине.
- Машины: CRUD, архив/восстановление, ручное освобождение, MQTT-пароль, статус связи.
- Программы и прайс: программы (коэффициент, фиксированная длительность, активность), длительности (базовая цена), округление (`ceil`/`round`/`none`, шаг), сортировка.
- Сервисы: статусы принтера, купюроприёмника, картридера и контейнеров, перезапуск сервисов и контейнеров.
- Настройки: реквизиты компании (название, ИНН, адрес, ККТ, телефон, сайт), часовой пояс чеков, параметры МодульКассы (URL, логин, пароль, retail point UUID), одноразовая ассоциация и статус credentials.
- Роли `admin` (изменения) и `viewer` (просмотр); регистрация по `ADMIN_REGISTRATION_KEY`.

### Безопасность, мониторинг, надёжность

- JWT RS256 в httpOnly cookie, CSRF double-submit для изменяющих запросов, rate limiting на `/auth/*`.
- Отдельный контур киоска: `/api/kiosk/*` требует `X-Kiosk-Token` и недоступен через админский прокси.
- `/health`, `/readyz` (проверка покрытия партиций `machine_events`), `/metrics` в формате Prometheus; Prometheus и Grafana в compose.
- Партиционирование `machine_events` по месяцам (`pg_partman` + `pg_cron`), перенос старых партиций в схему `archive`.
- Фоновые воркеры: `start_retry`, `cash_handler`, `card_handler` (очистка stale pending), фискальный воркер, очистка по TTL.
- Уведомления в MAX (`src/max_client.rs`): мониторы машин (MQTT) и сервисов (`card`, `cash`, `printer`) раз в `MONITOR_INTERVAL_SECS` присылают алерты о недоступности и восстановлении; события программ (`cycle_started`, `cycle_finished`, `cycle_failed`) — уведомления «Программа запущена / завершена (с ошибкой)» с машиной, заказом, временем и длительностью. Токен маскируется в логах, ошибки отправки мониторов повторяются на следующем тике (события программ не повторяются, дубликаты по `(event_id, ts)` не уведомляют). Уведомления сами сервисы не перезапускают.

## Стек

- **Backend:** Rust (`axum`, `sqlx`, `tokio`, `rumqttc`) — сервис `app` (`laundry-stats`).
- **DB:** PostgreSQL 16 + `pg_cron` + `pg_partman`.
- **MQTT:** Mosquitto с Dynamic Security и TLS.
- **Frontend:** Vue 3 + Vite:
  - админка `frontend/` (собирается в `dist/`, раздаётся nginx);
  - киоск `frontend/src/kiosk/` (собирается в `dist-kiosk/`, раздаётся nginx).
- **Оборудование и сервисы:** `cashcode-service`, `printer-service`, `card-service`.
- **Мониторинг:** Prometheus + Grafana.
- **CI/CD:** GitHub Actions (self-hosted runner).

## Структура репозитория

- `src/` — Rust-бэкенд (`http.rs` админ-API, `kiosk.rs` API киоска, `mqtt.rs`, `db.rs`, `pricing.rs`, `fiscal.rs` и др.)
- `frontend/` — Vue-админка и киоск
- `migrations/` — SQLx-миграции
- `mosquitto/` — конфиг и сертификаты Mosquitto
- `prometheus/` — конфиг Prometheus
- `emulator/` — эмулятор ESP32
- `stendScripts/smoke.md` — smoke-проверки на стенде
- `setup-ubuntu.sh` — первичная настройка стенда Ubuntu Desktop
- `stendScripts/DEPLOY.md` — пошаговое развёртывание, запуск, обновление и прошивка ESP32
- `PAGES.md` — краткое описание страниц админки и экранов киоска

## Сервисы Docker Compose

| Сервис | Назначение | Порт |
|---|---|---|
| `postgres` | PostgreSQL + pg_cron | `127.0.0.1:5432` |
| `mosquitto` | MQTT-брокер (TLS, Dynamic Security) | `${MQTT_PORT:-8883}` |
| `migrate` | одноразовые миграции БД | — |
| `app` | Rust-бэкенд/API | внутренний `8080` |
| `admin` | админка (nginx) | `8080` |
| `kiosk` | киоск (nginx) | `8081` |
| `cashcode-service` | приём наличных (купюроприёмник) | устройство `/dev/ttyS5` |
| `printer-service` | печать чеков | `3001` |
| `card-service` | банковский картридер | `127.0.0.1:3002` |
| `prometheus` | сбор метрик | `127.0.0.1:9090` |
| `grafana` | дашборды | `127.0.0.1:3000` |
| `esp32-emulator-1/2` | эмуляторы машин | — |

## Развёртывание и запуск

- **Стенд (Ubuntu Desktop):** пошаговый порядок развёртывания, запуска, настройки и обновления — [`stendScripts/DEPLOY.md`](stendScripts/DEPLOY.md). Первичная настройка автоматизирована скриптом [`setup-ubuntu.sh`](setup-ubuntu.sh).
- **Проверка после запуска:** [`stendScripts/smoke.md`](stendScripts/smoke.md).

### Локальная разработка

Backend:

```bash
cargo run
cargo run -- migrate
```

Админка:

```bash
cd frontend
npm install
npm run dev
```

Киоск:

```bash
cd frontend
npx vite --config vite.kiosk.config.js
```

Vite dev server проксирует API на `http://localhost:8080` (см. `frontend/vite.config.js`).

## Конфигурация

Основные переменные `.env` в корне (полный набор и порядок первичной настройки — в [`stendScripts/DEPLOY.md`](stendScripts/DEPLOY.md)):

- **БД и MQTT:** `POSTGRES_PASSWORD`, `MQTT_PORT`, `MQTT_TOPIC`, `MQTT_USERNAME`, `MQTT_PASSWORD`, `MQTT_PROVISIONER_USERNAME`, `MQTT_PROVISIONER_PASSWORD`, `MQTT_ADMIN_PASSWORD`, `MQTT_IP`
- **Безопасность:** `SECRET_KEY` (32 байта после base64), `KIOSK_TOKEN`, `ADMIN_REGISTRATION_KEY`, `JWT_PRIVATE_KEY_PATH`, `JWT_PUBLIC_KEY_PATH`, `COOKIE_SECURE`, `ADMIN_USERNAME`, `ADMIN_PASSWORD`
- **Сервисы и оборудование:** `CASHCODE_WEB_URL`, `LAUNDRY_PRINTER_URL`, `CARD_SERVICE_URL`, `CARD_TIMEOUT_MS`, `PRINTER_PORT`, `CASHCODE_PORT`, `CARD_SERIAL_PORT`, `CARD_SERIAL_BAUD`
- **Поведение:** `OPERATION_TTL_SECS`, `CYCLE_DURATION_IN_SECONDS`, `ALLOW_PRINT_ON_FISCAL_FAIL`, `LOCATION_SLUG`, `COMPANY_NAME`, `RUST_LOG`
- **Уведомления MAX:** `MAX_BOT_TOKEN` (или `MAX_BOT_TOKEN_FILE`), `MAX_CHAT_ID`, `MONITOR_INTERVAL_SECS`, `OFFLINE_THRESHOLD_SECS`
- **Эмуляторы:** `EMULATOR_MACHINE_NAME_1/2`, `EMULATOR_MACHINE_PASSWORD_1/2`

Для сборки киоска используется `frontend/.env` с `VITE_KIOSK_TOKEN` (создаётся `setup-ubuntu.sh` из `KIOSK_TOKEN`). `.env` содержит секреты и не коммитится.

## Эндпоинты и UI

Описание каждой страницы админки и каждого экрана киоска с их функционалом: [`PAGES.md`](PAGES.md).

- Админка: `http://localhost:8080/`
- Киоск: `http://localhost:8081/kiosk`
- Проверка живости: `GET /health`
- Готовность: `GET /readyz` (проверяет покрытие партиций БД)
- Метрики: `GET /metrics`
- API киоска: `/api/kiosk/*` (заголовок `X-Kiosk-Token`)
- Админ-API: `/api/*`, `/auth/*`, `/stats/*` (JWT cookie + CSRF для изменяющих запросов)
- Эмулятор оплаты: `/emulator/pay/{payment_id}`, `/emulator/webhook`

## Ручное освобождение машины (админ)

Если машина зависла в статусе `busy` (например, оплата/запуск были прерваны и события `cycle_finished`/`cycle_failed` не пришли), администратор может освободить её вручную.

- **UI:** админка (`/machines`) → кнопка **«Освободить»** (только для `busy`-машин, с подтверждением).
- **API:** `POST /api/machines/{id}/release` (требуется роль `admin`).

Что происходит в транзакции БД:
- `pending`-заказы машины переводятся в `cancelled`;
- ожидающие `start_retries` для `paid`-заказов машины переводятся в `cancelled` (чтобы отложенный автозапуск не сработал после ручного освобождения);
- статус машины `busy` → `free`;
- `paid`-заказы **не** меняются (история оплат сохраняется).

Использовать только если машина физически свободна: при реально идущей стирке ручное освобождение сделает её доступной для нового заказа до окончания цикла.

## Эксплуатация

```bash
# статус и логи
docker compose ps
docker compose logs -f app
docker compose logs -f mosquitto

# пересборка приложения
docker compose up -d --build app

# пересборка киоска
docker compose build --no-cache kiosk
docker compose up -d --force-recreate kiosk

# миграции
docker compose run --rm migrate
```

Обновление через CI и вручную, настройка после запуска и прошивка ESP32 описаны в [`stendScripts/DEPLOY.md`](stendScripts/DEPLOY.md).

## Примечания

- `app` проверяет TLS CA (`MQTT_CA_PATH`) и файлы JWT-ключей при старте.
- `start_retry` повторяет команду `start`, `cash_handler` опрашивает купюроприёмник, `card_handler` очищает зависшие pending-заказы.
- `machine_events` партиционирована; при недостаточном покрытии партиций `/readyz` вернёт ошибку.
- Данные БД, сертификаты и ключи хранятся в named volumes; `docker compose down` их сохраняет, `docker compose down -v` удаляет.

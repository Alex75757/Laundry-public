mod card_vtk_host;

use anyhow::Result;
use axum::{ extract::State, http::StatusCode, routing::{ get, post }, Json, Router };
use serde::{ Deserialize, Serialize };
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tower_http::trace::TraceLayer;

use card_vtk_host::{ CardHost, CardService };

#[derive(Clone)]
struct AppState {
    card: Arc<CardService>,
    port_name: Arc<String>,
    baud: u32,
}

#[derive(Debug, Deserialize)]
struct PaymentRequest {
    order_id: String,
    amount_rub: f64,
}

#[derive(Debug, Serialize)]
struct PaymentResponse {
    ok: bool,
    order_id: String,
    status: &'static str, // "paid" | "declined"
}

#[derive(Debug, Serialize)]
struct StatusResponse {
    connected: bool,
    busy: bool,
    /// Идёт оплата (покупатель вводит PIN / терминал думает).
    payment_in_progress: bool,
    /// Идёт переоткрытие порта.
    reconnecting: bool,
    port: String,
    baud: u32,
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok"}))
}

async fn status(State(state): State<AppState>) -> Json<StatusResponse> {
    // connected определяем по тому, можем ли мы взять host (не забирая надолго)
    let connected = {
        let guard = state.card.take_host().await;
        let was = guard.is_some();
        if let Some(h) = guard {
            state.card.put_host(h).await;
        }
        was
    };
    Json(StatusResponse {
        connected,
        busy: state.card.is_busy(),
        payment_in_progress: state.card.is_payment_in_progress(),
        reconnecting: state.card.is_port_reconnecting(connected),
        port: (*state.port_name).clone(),
        baud: state.baud,
    })
}

async fn payment(
    State(state): State<AppState>,
    Json(req): Json<PaymentRequest>
) -> Result<Json<PaymentResponse>, (StatusCode, Json<serde_json::Value>)> {
    if !state.card.try_start_payment() {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "payment already in progress"})),
        ));
    }
    // Сбрасываем залипший флаг отмены от прошлой оплаты — иначе он
    // убьёт первую же оплату следующего пользователя.
    state.card.clear_cancel();
    if !state.card.try_acquire() {
        state.card.finish_payment();
        return Err((StatusCode::CONFLICT, Json(serde_json::json!({"error": "terminal busy"}))));
    }

    // RAII: release при выходе
    struct Guard(Arc<CardService>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.finish_payment();
            self.0.release();
        }
    }
    let _guard = Guard(state.card.clone());

    let host = state.card
        .take_host().await
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "CARD terminal not connected"})),
            )
        })?;

    let amount_kopecks = (req.amount_rub * 100.0).round() as u64;
    let order_id = req.order_id.clone();

    let result = tokio::task
        ::spawn_blocking(move || {
            let mut host = host;
            let out = (|| -> Result<bool, String> {
                // VMC→POS (0x96FB) для всех трёх запросов
                host.send_idl_and_wait()?;
                host.send_vrp(amount_kopecks)?;
                host.send_fin() // без `?` — это уже Result<bool, String>
            })();
            (out, host)
        }).await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("join error: {e}")})),
            )
        })?;

    let (op_result, host) = result;

    match &op_result {
        // Порт мёртв: host НЕ возвращаем в пул — reconnect_loop переоткроет
        // порт. Отдаём 503 с "reconnecting", чтобы приложение не фейлило
        // заказ, а дало пользователю повторить позже.
        Err(e) if e.starts_with("io:") => {
            tracing::error!(
                error = %e,
                order_id = %order_id,
                "CARD serial io error — dropping host for reconnect"
            );
            drop(host);
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("reconnecting: {e}")})),
            ));
        }
        // Пользователь отменил оплату — 409, заказ отменяется отдельно
        // через cancel_order (сейчас 502 помечала заказ failed).
        Err(e) if e == "cancelled by user" => {
            state.card.put_host(host).await;
            return Err((StatusCode::CONFLICT, Json(serde_json::json!({"error": e}))));
        }
        _ => {
            state.card.put_host(host).await;
        }
    }

    match op_result {
        Ok(true) =>
            Ok(
                Json(PaymentResponse {
                    ok: true,
                    order_id,
                    status: "paid",
                })
            ),
        Ok(false) =>
            Ok(
                Json(PaymentResponse {
                    ok: false,
                    order_id,
                    status: "declined",
                })
            ),
        Err(e) => {
            tracing::error!(error = %e, order_id = %order_id, "CARD payment failed");
            Err((StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": e}))))
        }
    }
}

/// RAII-гард для итерации `reconnect_loop`: снимает `reconnecting` при любом
/// выходе из тела цикла (включая `continue`). `busy` не трогает — этот флаг
/// принадлежит payment/keepalive.
struct ReconnectGuard(Arc<CardService>);

impl Drop for ReconnectGuard {
    fn drop(&mut self) {
        self.0.finish_reconnect();
    }
}

/// Переподключение к порту.
async fn reconnect_loop(state: AppState) {
    let mut backoff = Duration::from_secs(2);
    loop {
        // 1. Атомарно захватываем право на работу с терминалом
        if !state.card.try_start_reconnect() {
            // Кто-то занят (payment, keepalive, другой reconnect) — ждём
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        tracing::debug!("reconnect acquired");

        // RAII: гарантированно снимаем reconnecting при выходе из итерации —
        // иначе любой `continue` залипший флаг навсегда и реконнект мёртв.
        // busy НЕ трогаем: его держит payment/keepalive, а сам мы его не брали.
        let _guard = ReconnectGuard(state.card.clone());

        // 2. host уже есть — порт жив, просто ждём (иначе hot-loop)
        {
            let mut guard = state.card.take_host().await;
            if let Some(h) = guard.take() {
                state.card.put_host(h).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        }

        // 3. host == None: если идёт оплатa/keepalive — порт занят, не открываем
        // второй fd на тот же tty, просто ждём и повторяем.
        if state.card.is_busy() {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }

        // 4. host == None и порт свободен → пробуем открыть
        match CardHost::new(&state.port_name, state.baud, state.card.cancel_handle()) {
            Ok(mut host) => {
                // Проверяем, что терминал готов (IDL → READY)
                match host.send_idl_and_wait() {
                    Ok(()) => {
                        tracing::info!(port = %state.port_name, baud = state.baud, "CARD port reopened and terminal READY");
                        state.card.put_host(host).await;
                        backoff = Duration::from_secs(2);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "port opened but terminal not READY — retry");
                        // host не кладём в пул, backoff
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    port = %state.port_name,
                    retry_in_secs = backoff.as_secs(),
                    "CARD port not available"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
}

/// Keepalive: раз в `keepalive_secs` (из тега 0x05 в ответе IDL)
/// шлём IDL, если терминал не занят. Без этого терминал уходит
/// в INACTIVE через 3*Tk+8 секунд молчания.
async fn keepalive_loop(state: AppState) {
    loop {
        // Спим keepalive_secs из последнего IDL (по умолчанию 10)
        let secs = {
            let guard = state.card.take_host().await;
            let secs = guard
                .as_ref()
                .map(|h| h.keepalive_secs())
                .unwrap_or(10);
            if let Some(h) = guard {
                state.card.put_host(h).await;
            }
            secs
        };
        tokio::time::sleep(Duration::from_secs(secs.max(1) as u64)).await;

        // Не шлём IDL, если идёт операция
        if !state.card.try_acquire() {
            tracing::debug!("keepalive: terminal busy, skip");
            continue;
        }

        let host_opt = state.card.take_host().await;
        if let Some(mut host) = host_opt {
            match host.send_idl_and_wait() {
                Ok(()) => state.card.put_host(host).await,
                Err(e) if e.starts_with("io:") => {
                    // Порт мёртв — выбрасываем host, reconnect откроет заново.
                    // Заодно status() начнёт отдавать connected=false.
                    tracing::warn!(error = %e, "keepalive IDL io error — dropping host");
                    drop(host);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "keepalive IDL failed");
                    state.card.put_host(host).await;
                }
            }
        }

        state.card.release();
    }
}

/// Следит за наличием файла устройства `/dev/ttyUSB0` (или того, что в `CARD_SERIAL_PORT`).
///
/// Зачем: `keepalive_loop` шлёт IDL раз в `keepalive_secs` (терминал просит 600 с),
/// поэтому физическое отключение USB `card-service` замечает только при следующей
/// операции или keepalive — до 10 минут. Всё это время `/api/status` отдаёт
/// `connected: true`, и киоск считает оплату картой доступной.
///
/// `port_watcher` проверяет `Path::exists` раз в 5 секунд и при исчезновении порта
/// выбрасывает `host` из пула → `status()` отдаёт `connected: false` →
/// `availability::check_card` видит `card_disconnected`.
async fn port_watcher(state: AppState) {
    let port_path = (*state.port_name).clone();
    let mut was_ok = true;

    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;

        if state.card.is_busy() || state.card.is_payment_in_progress() {
            continue;
        }

        let ok = match
            serialport::new(&port_path, state.baud).timeout(Duration::from_millis(200)).open()
        {
            Ok(mut port) => {
                use std::io::Read;
                let mut buf = [0u8; 1];
                match port.read(&mut buf) {
                    Ok(_) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => true,
                    Err(_) => false,
                }
            }
            Err(_) => false,
        };

        if !ok && was_ok {
            // Порт пропал — выбрасываем host
            let mut guard = state.card.take_host().await;
            if guard.take().is_some() {
                tracing::warn!(port = %port_path, "port lost — dropping host");
            }
        }

        if ok && !was_ok {
            // Порт появился — если host ещё нет, пробуем открыть и восстановить
            let host_present = {
                let guard = state.card.take_host().await;
                let has = guard.is_some();
                if let Some(h) = guard {
                    state.card.put_host(h).await;
                }
                has
            };

            if !host_present {
                match CardHost::new(&port_path, state.baud, state.card.cancel_handle()) {
                    Ok(host) => {
                        tracing::info!(port = %port_path, "port appeared — host restored");
                        state.card.put_host(host).await;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "port appeared but host open failed");
                    }
                }
            }
        }

        was_ok = ok;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber
        ::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())
        )
        .init();

    let port_name = std::env::var("CARD_SERIAL_PORT").unwrap_or_else(|_| "/dev/ttyUSB0".into());
    let baud: u32 = std::env
        ::var("CARD_SERIAL_BAUD")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(115_200);
    let addr: SocketAddr = std::env
        ::var("CARD_SERVICE_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:3002".into())
        .parse()?;

    tracing::info!(port = %port_name, baud, "starting card-service");

    let state = AppState {
        card: Arc::new(CardService::new()),
        port_name: Arc::new(port_name),
        baud,
    };

    tokio::spawn(reconnect_loop(state.clone()));
    tokio::spawn(keepalive_loop(state.clone()));
    tokio::spawn(port_watcher(state.clone()));

    let app = Router::new()
        .route("/health", get(health))
        .route("/api/status", get(status))
        .route("/api/payment", post(payment))
        .route("/api/payment/abort", post(abort_payment))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("card-service listening on {}", addr);

    axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = signal::ctrl_c().await;
    }).await?;
    Ok(())
}
async fn abort_payment(State(state): State<AppState>) -> Json<serde_json::Value> {
    if state.card.is_payment_in_progress() {
        state.card.request_cancel();
        Json(serde_json::json!({"ok": true, "action": "cancel_requested"}))
    } else {
        state.card.clear_cancel();
        Json(serde_json::json!({"ok": true, "action": "already_idle"}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Регрессия P0-1: раньше Guard в reconnect_loop вызывал только `release()`,
    /// и любой `continue` (host уже есть / порт занят) залипал `reconnecting`
    /// навсегда → `try_start_reconnect()` всегда false → реконнект мёртв.
    #[test]
    fn reconnect_guard_clears_reconnecting_on_drop() {
        let card = Arc::new(CardService::new());
        assert!(card.try_start_reconnect());
        assert!(card.is_reconnecting());
        drop(ReconnectGuard(card.clone()));
        assert!(!card.is_reconnecting());
        // повторный захват должен пройти
        assert!(card.try_start_reconnect());
    }

    /// `continue` внутри тела цикла тоже обязан снимать флаг.
    #[test]
    fn continue_path_does_not_leak_reconnecting() {
        let card = Arc::new(CardService::new());
        for _ in 0..3 {
            assert!(card.try_start_reconnect(), "reconnecting залип после continue");
            let _guard = ReconnectGuard(card.clone());
            continue;
        }
        assert!(!card.is_reconnecting());
    }

    /// Гард не имеет права сбивать `busy`, удерживаемый payment/keepalive.
    #[test]
    fn reconnect_guard_does_not_touch_busy() {
        let card = Arc::new(CardService::new());
        assert!(card.try_acquire());
        drop(ReconnectGuard(card.clone()));
        assert!(card.is_busy(), "busy нельзя сбивать из reconnect");
        card.release();
    }

    /// Регрессия: `reconnecting` — лок итерации reconnect_loop, и цикл держит
    /// его всю итерацию, включая `sleep(5)`. Если отдавать флаг как есть,
    /// здоровый терминал вечно показывает «переподключается» на фронте.
    #[test]
    fn status_reconnecting_only_when_port_lost() {
        let card = Arc::new(CardService::new());

        // Здоровое состояние: цикл захватил флаг и спит с host в пуле.
        assert!(card.try_start_reconnect());
        assert!(!card.is_port_reconnecting(true), "порта на месте — это не реконнект");

        // Порт потерян, терминал простаивает → идёт переоткрытие.
        assert!(card.is_port_reconnecting(false));

        // Идёт оплата: host вне пула, busy+payment подняты — это не реконнект.
        assert!(card.try_acquire());
        assert!(card.try_start_payment());
        assert!(!card.is_port_reconnecting(false), "оплата ≠ реконнект");
        card.finish_payment();
        card.release();

        // Итерация завершилась, лок снят → переоткрытия нет.
        card.finish_reconnect();
        assert!(!card.is_port_reconnecting(false));
    }
}

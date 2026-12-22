mod escpos;
mod printer;
mod qr;

use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use escpos::{render_receipt, ReceiptRequest};
use printer::{Printer, SharedPrinter};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Clone)]
struct AppState {
    printer: SharedPrinter,
    /// Результат последнего probe(). Обновляется фоновым таском.
    ready: Arc<AtomicBool>,
    /// Последняя ошибка probe() (для /health). Пустая строка — нет ошибки.
    last_error: Arc<std::sync::Mutex<Option<String>>>,
}

async fn print(
    State(state): State<AppState>,
    Json(req): Json<ReceiptRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let bytes = render_receipt(&req);

    let mut p = state.printer.lock().await;
    p.print(&bytes).map_err(|e| {
        tracing::error!(error = %e, order_id = %req.order_id, "print failed");
        (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    })?;

    tracing::info!(order_id = %req.order_id, "printed");
    Ok(Json(serde_json::json!({
        "ok": true,
        "order_id": req.order_id,
    })))
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let ready = state.ready.load(Ordering::Acquire);
    let error = state.last_error.lock().unwrap().clone();

    Json(serde_json::json!({
        "status": if ready { "ok" } else { "degraded" },
        "service": "laundry-printer",
        "ready": ready,
        "error": error,
    }))
}

/// Фоновый health-check: раз в 3 секунды берёт Mutex, вызывает probe(),
/// обновляет AtomicBool и last_error. Если probe() завис — /health всё равно
/// отвечает (читает последнее известное значение), а не блокируется.
async fn probe_loop(state: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;

        // Берём Mutex. Если /print сейчас печатает — ждём, это нормально.
        // Но /health не ждёт: он читает AtomicBool.
        let mut p = state.printer.lock().await;
        match p.probe() {
            Ok(()) => {
                state.ready.store(true, Ordering::Release);
                *state.last_error.lock().unwrap() = None;
            }
            Err(e) => {
                tracing::warn!(error = %e, "probe failed");
                state.ready.store(false, Ordering::Release);
                *state.last_error.lock().unwrap() = Some(e);
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let port_name = match std::env::var("PRINTER_PORT") {
        Ok(v) if !v.is_empty() => {
            tracing::info!("Printer: используем порт из PRINTER_PORT={:?}", v);
            v
        }
        Ok(_) => {
            let def = if cfg!(windows) { "COM3".to_string() } else { "/dev/ttyUSB0".to_string() };
            tracing::warn!("Printer: PRINTER_PORT задан пустым, используем дефолт {:?}", def);
            def
        }
        Err(e) => {
            let def = if cfg!(windows) { "COM3".to_string() } else { "/dev/ttyUSB0".to_string() };
            tracing::warn!("Printer: PRINTER_PORT не задан ({}), используем дефолт {:?}", e, def);
            def
        }
    };

    let printer = Printer::open(&port_name).map_err(|e| {
        tracing::error!(port = %port_name, error = %e, "failed to open printer port");
        e
    })?;
    tracing::info!(port = %port_name, baud = 115_200, "laundry-printer: port opened");

    let state = AppState {
        printer: Arc::new(Mutex::new(printer)),
        ready: Arc::new(AtomicBool::new(true)),
        last_error: Arc::new(std::sync::Mutex::new(None)),
    };

    // Фоновый probe
    tokio::spawn(probe_loop(state.clone()));

    let app = Router::new()
        .route("/print", post(print))
        .route("/health", get(health))
        .with_state(state);

    let addr = std::env::var("PRINTER_ADDR").unwrap_or_else(|_| "0.0.0.0:3001".to_string());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("laundry-printer listening on {}", addr);

    axum::serve(listener, app).await?;
    Ok(())
}
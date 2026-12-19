use chrono::{FixedOffset, Local};
use serialport::{self, ClearBuffer};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
// ─────────────────────────────────────────────
// CardService: обёртка над портом + busy-флаг
// ─────────────────────────────────────────────
pub struct CardService {
    host: tokio::sync::Mutex<Option<CardHost>>,
    busy: std::sync::atomic::AtomicBool,
    payment_in_progress: AtomicBool,
    reconnecting: std::sync::atomic::AtomicBool,
    cancel_requested: Arc<AtomicBool>,
}

impl CardService {
    pub fn new() -> Self {
        Self {
            host: tokio::sync::Mutex::new(None),
            busy: std::sync::atomic::AtomicBool::new(false),
            payment_in_progress: AtomicBool::new(false),
            reconnecting: std::sync::atomic::AtomicBool::new(false),
            cancel_requested: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn with_host(host: CardHost) -> Self {
        Self {
            host: tokio::sync::Mutex::new(Some(host)),
            busy: std::sync::atomic::AtomicBool::new(false),
            payment_in_progress: AtomicBool::new(false),
            reconnecting: std::sync::atomic::AtomicBool::new(false),
            cancel_requested: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn try_acquire(&self) -> bool {
        let ok = !self.busy.swap(true, std::sync::atomic::Ordering::AcqRel);
        if !ok {
            tracing::debug!("CARD busy: acquire failed");
        }
        ok
    }
    pub fn release(&self) {
        tracing::debug!("CARD busy released");
        self.busy.store(false, std::sync::atomic::Ordering::Release);
    }
    pub fn is_busy(&self) -> bool {
        self.busy.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn try_start_payment(&self) -> bool {
        !self.payment_in_progress.swap(true, Ordering::AcqRel)
    }
    pub fn finish_payment(&self) {
        self.payment_in_progress.store(false, Ordering::Release);
    }
    pub fn is_payment_in_progress(&self) -> bool {
        self.payment_in_progress.load(Ordering::Acquire)
    }
    pub async fn take_host(&self) -> Option<CardHost> {
        self.host.lock().await.take()
    }
    pub async fn put_host(&self, host: CardHost) {
        *self.host.lock().await = Some(host);
    }
    pub fn try_start_reconnect(&self) -> bool {
        !self.reconnecting.swap(true, Ordering::AcqRel)
    }
    pub fn finish_reconnect(&self) {
        self.reconnecting.store(false, Ordering::Release);
    }
    pub fn is_reconnecting(&self) -> bool {
        self.reconnecting.load(Ordering::Acquire)
    }
    /// Переоткрытие порта глазами `/api/status`.
    ///
    /// `reconnecting` — это лок итерации `reconnect_loop`, и цикл держит его
    /// всю итерацию, включая паузы `sleep(5)`/`sleep(backoff)`. В здоровом
    /// состоянии порт на месте и цикл спит с поднятым флагом, поэтому одного
    /// `is_reconnecting()` мало — он врал бы «переподключается» постоянно.
    ///
    /// Переоткрытие идёт только когда порт реально потерян, а терминал не
    /// занят оплатой/keepalive (у них host тоже временно вне пула).
    pub fn is_port_reconnecting(&self, host_present: bool) -> bool {
        self.is_reconnecting()
            && !host_present
            && !self.is_busy()
            && !self.is_payment_in_progress()
    }
    pub fn request_cancel(&self) {
        self.cancel_requested.store(true, Ordering::Release);
        tracing::info!("CARD cancel requested");
    }

    pub fn clear_cancel(&self) {
        self.cancel_requested.store(false, Ordering::Release);
    }

    pub fn is_cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::Acquire)
    }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        self.cancel_requested.clone()
    }
}

impl Default for CardService {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────
// Утилиты
// ─────────────────────────────────────────────

/// I/O-ошибка порта (порт мёртв/отвалился). Помечается префиксом `io: `,
/// чтобы вызывающий код выбрасывал host и давал reconnect переоткрыть порт.
fn io_err(e: std::io::Error) -> String {
    format!("io: {e}")
}

fn is_io_err(msg: &str) -> bool {
    msg.starts_with("io:")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02X}", b)).collect()
}

fn parse_u64_ascii(value: &[u8]) -> Option<u64> {
    std::str::from_utf8(value).ok()?.trim().parse().ok()
}

fn parse_u8_ascii(value: &[u8]) -> Option<u8> {
    parse_u64_ascii(value).and_then(|n| u8::try_from(n).ok())
}

// ─────────────────────────────────────────────
// Протокол CARD
// ─────────────────────────────────────────────

/// Направление кадра CARD.
/// - `VmcToPos` → 0x96FB (киоск/VMC → терминал: IDL, VRP, FIN)
/// - `PosToVmc` → 0x97FB (терминал/POS → киоск: ответы)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardDirection {
    VmcToPos,
    PosToVmc,
}

impl CardDirection {
    pub fn discriminator(self) -> u16 {
        match self {
            CardDirection::VmcToPos => 0x96FB,
            CardDirection::PosToVmc => 0x97FB,
        }
    }
}

/// CRC16-CCITT (полином 0x1021, начальное значение 0xFFFF).
fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Собирает пакет CARD:
/// [0x1F][Length 2b][Protocol discriminator 2b][TLV][CRC16 2b]
fn build_packet(tlv_data: &[u8], direction: CardDirection) -> Vec<u8> {
    let length = (2 + tlv_data.len()) as u16;

    let mut packet = Vec::with_capacity(1 + 2 + 2 + tlv_data.len() + 2);
    packet.push(0x1F);
    packet.extend_from_slice(&length.to_be_bytes());
    packet.extend_from_slice(&direction.discriminator().to_be_bytes());
    packet.extend_from_slice(tlv_data);

    let crc = crc16(&packet);
    packet.extend_from_slice(&crc.to_be_bytes());
    packet
}

/// Кодирует TLV параметр (Tag, Length, Value).
/// Для простоты — однобайтовая длина (макс 127 байт).
fn encode_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut tlv = Vec::new();
    tlv.push(tag);
    tlv.push(value.len() as u8);
    tlv.extend_from_slice(value);
    tlv
}

/// Строка местного времени (тег 0x11) в формате YYYYMMDDTHHMMSS+HHMM (20 байт).
/// Явно используем смещение +03:00 (Москва), независимо от системного часового пояса.
fn local_time_value() -> Vec<u8> {
    let offset = FixedOffset::east_opt(3 * 3600).unwrap(); // +03:00
    let now = Local::now().with_timezone(&offset);
    now.format("%Y%m%dT%H%M%S%z").to_string().into_bytes()
}

/// Извлекает TLV параметры из Application Message.
fn parse_tlv(data: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut result = Vec::new();
    let mut i = 0;
    while i + 1 < data.len() {
        let tag = data[i];
        let len = data[i + 1] as usize;
        i += 2;
        if i + len > data.len() {
            break;
        }
        let value = data[i..i + len].to_vec();
        result.push((tag, value));
        i += len;
    }
    result
}

/// Буферный парсер кадров CARD.
///
/// Копит байты в `buf`, ищет `0x1F`, проверяет длину и CRC.
/// При ошибке (не тот стартовый байт / битый CRC / неверная длина)
/// сдвигается на 1 байт и продолжает — так `read_exact` не теряет
/// синхронизацию, если из кадра пришло 3 байта из 5.
struct CardFrameParser {
    buf: Vec<u8>,
}

impl CardFrameParser {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
        }
    }

    /// Добавить прочитанные байты в буфер.
    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Попытаться извлечь один кадр.
    /// Ok(Some(tlv)) — кадр найден и CRC сошёлся.
    /// Ok(None) — данных пока мало, нужно ещё.
    /// Err(String) — фатальная ошибка парсера (не используется, всё невалидное
    ///                отбрасывается сдвигом на 1 байт).
    fn try_extract(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            // 1. Найти стартовый байт 0x1F
            let start = match self.buf.iter().position(|&b| b == 0x1F) {
                Some(p) => p,
                None => {
                    // Мусор без 0x1F — выбросить (но оставить хвост
                    // на случай, если 0x1F придёт в следующем чанке — его нет,
                    // так что можно чистить всё)
                    self.buf.clear();
                    return Ok(None);
                }
            };
            if start > 0 {
                tracing::debug!(skipped = start, "parser: skipped garbage before 0x1F");
                self.buf.drain(..start);
            }

            // 2. Нужно минимум 5 байт заголовка
            if self.buf.len() < 5 {
                return Ok(None);
            }

            // 3. Проверить длину
            let length = u16::from_be_bytes([self.buf[1], self.buf[2]]) as usize;
            if length < 2 || length > 4096 {
                tracing::debug!(length, "parser: invalid length, shifting 1 byte");
                self.buf.drain(..1);
                continue;
            }

            // 4. Полный кадр: 1 (start) + 2 (len) + length (disc+TLV) + 2 (CRC)
            let total = 1 + 2 + length + 2;
            if self.buf.len() < total {
                return Ok(None);
            }

            let frame = &self.buf[..total];

            // 5. CRC считается от 0x1F до последнего байта TLV
            let crc_calc = crc16(&frame[..frame.len() - 2]);
            let crc_recv = u16::from_be_bytes([frame[frame.len() - 2], frame[frame.len() - 1]]);
            if crc_calc != crc_recv {
                tracing::debug!(
                    crc_calc = %format!("{crc_calc:04X}"),
                    crc_recv = %format!("{crc_recv:04X}"),
                    "parser: CRC mismatch, shifting 1 byte"
                );
                self.buf.drain(..1);
                continue;
            }

            // 6. Кадр валиден: вырезаем TLV (без заголовка и CRC)
            let disc = u16::from_be_bytes([frame[3], frame[4]]);
            let tlv_data = frame[5..frame.len() - 2].to_vec();
            self.buf.drain(..total);

            let disc_name = match disc {
                0x96FB => "VmcToPos",
                0x97FB => "PosToVmc",
                _ => "unknown",
            };
            tracing::debug!(
                disc = %format!("{disc:04X}"),
                disc_name,
                tlv = %hex(&tlv_data),
                "CARD frame received"
            );

            return Ok(Some(tlv_data));
        }
    }
}

// ─────────────────────────────────────────────
// CardHost на serialport
// ─────────────────────────────────────────────
pub struct CardHost {
    port: Box<dyn serialport::SerialPort>,
    parser: CardFrameParser,
    /// Номер операции (тег 0x03). Сквозной до следующего VRP.
    operation_number: u8,
    /// Сумма последнего подтверждённого VRP (в копейках).
    last_vrp_amount: u64,
    /// Keepalive-интервал из тега 0x05 (секунды). По умолчанию 10.
    keepalive_secs: u32,
    /// Время последней отправки IDL (для троттлинга ≤ 1 запроса в 10 секунд).
    last_idl_sent: Option<Instant>,
    cancel_requested: Arc<AtomicBool>,
}

impl CardHost {
    pub fn new(
        port_name: &str,
        baud_rate: u32,
        cancel_requested: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let port = serialport::new(port_name, baud_rate)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(serialport::FlowControl::None)
            // Маленький таймаут: окно ожидания всё равно контролирует
            // дедлайн вызывающего кода (send_idl_and_wait, send_vrp, send_fin).
            .timeout(Duration::from_millis(100))
            .open()
            .map_err(|e| format!("Не удалось открыть порт {port_name}: {e}"))?;

        port.clear(ClearBuffer::All)
            .map_err(|e| format!("clear buffer failed: {e}"))?;

        tracing::info!(port = %port_name, baud = baud_rate, "CARD port opened");

        Ok(CardHost {
            port,
            parser: CardFrameParser::new(),
            operation_number: 0,
            last_vrp_amount: 0,
            keepalive_secs: 10,
            last_idl_sent: None,
            cancel_requested,
        })
    }

    /// Публичный геттер для фонового keepalive-таска.
    pub fn keepalive_secs(&self) -> u32 {
        self.keepalive_secs
    }

    /// Прочитать один чанк с порта и попробовать извлечь кадр.
    /// Возвращает Some(tlv) при валидном кадре, None — если данных мало
    /// (нужно ещё читать) или чанк пуст.
    fn poll_frame(&mut self) -> Result<Option<Vec<u8>>, String> {
        // Сначала — попытка извлечь из уже накопленного буфера
        if let Some(tlv) = self.parser.try_extract()? {
            return Ok(Some(tlv));
        }

        // Затем — читаем ещё
        let mut chunk = [0u8; 256];
        match self.port.read(&mut chunk) {
            Ok(n) if n > 0 => {
                self.parser.feed(&chunk[..n]);
                self.parser.try_extract()
            }
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(None),
            Err(e) => Err(io_err(e)),
        }
    }

    /// Отправляет IDL и ждет ответа (до 3 попыток с интервалом 250 мс).
    ///
    /// При успехе вытаскивает теги 0x03 (номер операции) и 0x05 (keepalive)
    /// из ответа, чтобы следующий VRP шёл с известным терминалу номером.
    pub fn send_idl_and_wait(&mut self) -> Result<(), String> {
        // Троттлинг: не чаще одного IDL в 10 секунд
        if let Some(last) = self.last_idl_sent {
            let elapsed = last.elapsed();
            let min_interval = Duration::from_secs(10);
            if elapsed < min_interval {
                let wait = min_interval - elapsed;
                tracing::debug!(
                    wait_ms = wait.as_millis() as u64,
                    "IDL throttled: waiting before next send"
                );
                std::thread::sleep(wait);
            }
        }
        let mut tlv = encode_tlv(0x01, b"IDL");
        tlv.extend(encode_tlv(0x11, &local_time_value()));
        tlv.extend(encode_tlv(0x12, b"STATUS"));

        let packet = build_packet(&tlv, CardDirection::VmcToPos);

        for attempt in 1..=3 {
            tracing::info!(
                attempt,
                disc = "96FB",
                packet = %hex(&packet),
                "sending IDL (VMC→POS)"
            );
            self.port.write_all(&packet).map_err(io_err)?;
            self.port.flush().map_err(io_err)?;

            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(250) {
                match self.poll_frame() {
                    Ok(Some(response_tlv)) => {
                        let mut is_idl = false;
                        let mut op: Option<u8> = None;
                        let mut ka: Option<u32> = None;

                        for (tag, val) in parse_tlv(&response_tlv) {
                            match tag {
                                0x01 if val == b"IDL" => is_idl = true,
                                0x03 => op = parse_u8_ascii(&val),
                                0x05 => ka = parse_u64_ascii(&val).map(|n| n as u32),
                                _ => {}
                            }
                        }

                        if is_idl {
                            if let Some(n) = op {
                                self.operation_number = n;
                            }
                            if let Some(secs) = ka {
                                self.keepalive_secs = secs.max(1);
                            }

                            // 1. Ищем 0x12 (STATUS) в текущем пакете
                            let mut state: Option<String> = None;
                            for (tag, val) in &parse_tlv(&response_tlv) {
                                if *tag == 0x12 {
                                    if let Ok(s) = std::str::from_utf8(val) {
                                        let decoded =
                                            s.split('=').last().unwrap_or(s).trim().to_string();
                                        tracing::info!(raw = %s, state = %decoded, "IDL: STATUS decoded");
                                        state = Some(decoded);
                                    }
                                }
                            }

                            tracing::info!(
                                op = self.operation_number,
                                keepalive_secs = self.keepalive_secs,
                                response_hex = %hex(&response_tlv),
                                "IDL confirmed"
                            );

                            // 2. Если 0x12 не было — подождать ещё 500 мс (терминал может слать STATUS отдельно)
                            if state.is_none() {
                                let deadline = Instant::now() + Duration::from_millis(500);
                                while Instant::now() < deadline {
                                    match self.poll_frame() {
                                        Ok(Some(extra_tlv)) => {
                                            tracing::debug!(
                                                extra_hex = %hex(&extra_tlv),
                                                "extra frame while waiting for STATUS"
                                            );
                                            for (tag, val) in parse_tlv(&extra_tlv) {
                                                if tag == 0x12 {
                                                    if let Ok(s) = std::str::from_utf8(&val) {
                                                        let decoded = s
                                                            .split('=')
                                                            .last()
                                                            .unwrap_or(s)
                                                            .trim()
                                                            .to_string();
                                                        tracing::info!(
                                                            raw = %s,
                                                            state = %decoded,
                                                            "STATUS decoded (separate frame)"
                                                        );
                                                        state = Some(decoded);
                                                    }
                                                }
                                            }
                                            if state.is_some() {
                                                break;
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
                                            if is_io_err(&e) {
                                                return Err(e);
                                            }
                                            tracing::debug!(error = %e, "STATUS extra read failed")
                                        }
                                    }
                                }
                            }

                            // 3. Проверяем READY
                            if let Some(s) = state {
                                if s != "READY" {
                                    tracing::warn!(state = %s, "terminal is not READY");
                                    return Err(format!("terminal not ready: STATE={s}"));
                                }
                            }

                            return Ok(());
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if is_io_err(&e) {
                            return Err(e);
                        }
                        tracing::debug!(error = %e, "IDL read attempt failed");
                    }
                }
            }
        }
        Err("Не удалось получить ответ IDL после 3 попыток".to_string())
    }

    /// Отправляет VRP с суммой в копейках.
    ///
    /// При отказе (0x04 == 0) — сначала post-VRP IDL, потом Err,
    /// чтобы терминал не остался в «ожидании FIN».
    pub fn send_vrp(&mut self, amount_kopecks: u64) -> Result<(), String> {
        self.operation_number = self.operation_number.wrapping_add(1);
        let op_num = self.operation_number;

        let mut tlv = encode_tlv(0x01, b"VRP");
        tlv.extend(encode_tlv(0x03, op_num.to_string().as_bytes())); // ASCII
        tlv.extend(encode_tlv(0x04, amount_kopecks.to_string().as_bytes())); // ASCII
        tlv.extend(encode_tlv(0x11, &local_time_value()));

        let packet = build_packet(&tlv, CardDirection::VmcToPos);

        tracing::info!(
            op_num,
            amount_kopecks,
            disc = "96FB",
            packet = %hex(&packet),
            "sending VRP (VMC→POS)"
        );
        self.port.write_all(&packet).map_err(io_err)?;
        self.port.flush().map_err(io_err)?;

        let deadline = Instant::now() + Duration::from_secs(65);
        while Instant::now() < deadline {
            if self.cancel_requested.load(Ordering::Acquire) {
                tracing::info!("VRP cancelled by user (card not presented)");
                self.cancel_requested.store(false, Ordering::Release);

                // ABR — прервать ожидание карты
                if let Err(e) = self.send_abr() {
                    tracing::warn!(error = %e, "send_abr failed");
                }

                // IDL — вернуть терминал в IDLE
                if let Err(e) = self.send_idl_and_wait() {
                    tracing::warn!(error = %e, "post-ABR IDL failed");
                }

                return Err("cancelled by user".to_string());
            }
            match self.poll_frame() {
                Ok(Some(response_tlv)) => {
                    tracing::info!(
                        response_hex = %hex(&response_tlv),
                        "VRP  hex response received"
                    );
                    let mut is_vrp = false;
                    let mut amount_in_response: Option<u64> = None;
                    let mut op_in_response: Option<u8> = None;

                    for (tag, val) in parse_tlv(&response_tlv) {
                        match tag {
                            0x01 if val == b"VRP" => is_vrp = true,
                            0x03 => op_in_response = parse_u8_ascii(&val),
                            0x04 => amount_in_response = parse_u64_ascii(&val),
                            _ => {}
                        }
                    }

                    if is_vrp {
                        // Карта приложена → отмена больше невозможна
                        self.cancel_requested.store(false, Ordering::Release);
                    }

                    if let Some(n) = op_in_response {
                        self.operation_number = n;
                    }

                    match amount_in_response {
                        Some(0) => {
                            tracing::warn!(op_num, "VRP declined by terminal (amount=0)");
                            // post-VRP IDL: терминал не должен остаться в ожидании FIN
                            if let Err(e) = self.send_idl_and_wait() {
                                tracing::warn!(error = %e, "post-VRP IDL failed");
                            }
                            return Err("VRP declined by terminal (amount is 0)".to_string());
                        }
                        Some(amount) => {
                            tracing::info!(op_num, amount, "VRP confirmed");
                            self.last_vrp_amount = amount;
                            return Ok(());
                        }
                        None => {
                            tracing::warn!(op_num, "VRP response missing 0x04, continue waiting");
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if is_io_err(&e) {
                        // Порт мёртв — не ждём 65-секундного таймаута
                        return Err(e);
                    }
                    tracing::debug!(error = %e, "VRP read attempt failed");
                }
            }
        }

        // Таймаут — тоже возвращаем терминал в IDLE
        if let Err(e) = self.send_idl_and_wait() {
            tracing::warn!(error = %e, "post-VRP IDL failed after timeout");
        }
        Err("Таймаут ожидания подтверждения VRP".to_string())
    }
    fn send_abr(&mut self) -> Result<(), String> {
        let tlv = encode_tlv(0x01, b"ABR");
        let packet = build_packet(&tlv, CardDirection::VmcToPos);
        tracing::info!(packet = %hex(&packet), "sending ABR (cancel)");
        self.port.write_all(&packet).map_err(io_err)?;
        self.port.flush().map_err(io_err)
    }

    /// Отправляет FIN и ждет финального результата.
    ///
    /// Результат — сравнение 0x04 в ответе с last_vrp_amount.
    /// После FIN (успех/отказ/таймаут) — сразу post-FIN IDL.
    pub fn send_fin(&mut self) -> Result<bool, String> {
        let op_num = self.operation_number;
        let amount = self.last_vrp_amount;

        let mut tlv = encode_tlv(0x01, b"FIN");
        tlv.extend(encode_tlv(0x03, op_num.to_string().as_bytes())); // ASCII
        tlv.extend(encode_tlv(0x04, amount.to_string().as_bytes())); // ASCII
        tlv.extend(encode_tlv(0x11, &local_time_value()));

        let packet = build_packet(&tlv, CardDirection::VmcToPos);

        tracing::info!(
            op_num,
            amount,
            disc = "96FB",
            packet = %hex(&packet),
            "sending FIN (VMC→POS)"
        );
        self.port.write_all(&packet).map_err(io_err)?;
        self.port.flush().map_err(io_err)?;

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut fin_result: Option<bool> = None;

        while Instant::now() < deadline {
            match self.poll_frame() {
                Ok(Some(response_tlv)) => {
                    tracing::info!(
                        response_hex = %hex(&response_tlv),
                        "FIN hex response received"
                    );
                    let mut is_fin = false;
                    let mut amount_in_response: Option<u64> = None;

                    for (tag, val) in parse_tlv(&response_tlv) {
                        match tag {
                            0x01 if val == b"FIN" => is_fin = true,
                            0x04 => amount_in_response = parse_u64_ascii(&val),
                            _ => {}
                        }
                    }

                    if !is_fin {
                        continue;
                    }

                    match amount_in_response {
                        Some(a) if a == amount => {
                            tracing::info!(op_num, amount, "FIN approved");
                            fin_result = Some(true);
                            break;
                        }
                        Some(a) => {
                            tracing::warn!(
                                op_num,
                                requested = amount,
                                received = a,
                                "FIN declined (amount mismatch)"
                            );
                            fin_result = Some(false);
                            break;
                        }
                        None => {
                            tracing::warn!(op_num, "FIN response missing 0x04");
                            fin_result = Some(false);
                            break;
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if is_io_err(&e) {
                        return Err(e);
                    }
                    tracing::debug!(error = %e, "FIN read attempt failed");
                }
            }
        }

        // post-FIN IDL — при любом исходе
        match self.send_idl_and_wait() {
            Ok(()) => tracing::info!("post-FIN IDL sent, terminal ready"),
            Err(e) => tracing::warn!(
                error = %e,
                "post-FIN IDL failed (terminal may need manual reset)"
            ),
        }

        match fin_result {
            Some(approved) => Ok(approved),
            None => Err("Таймаут ожидания результата FIN".to_string()),
        }
    }
    fn send_status_and_check(&mut self) -> Result<(), String> {
        let tlv = encode_tlv(0x12, b"STATUS");
        let packet = build_packet(&tlv, CardDirection::VmcToPos);

        tracing::debug!(packet = %hex(&packet), "sending STATUS request");

        self.port.write_all(&packet).map_err(io_err)?;
        self.port.flush().map_err(io_err)?;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.poll_frame() {
                Ok(Some(response_tlv)) => {
                    // 1. Логируем сырой hex
                    tracing::debug!(response_hex = %hex(&response_tlv), "STATUS raw response");

                    // 2. Парсим TLV и ищем тег 0x12
                    let params = parse_tlv(&response_tlv);
                    for (tag, val) in &params {
                        if *tag == 0x12 {
                            if let Ok(s) = std::str::from_utf8(val) {
                                // 3. Расшифровываем: "STATE=READY" или просто "READY"
                                let state = s.split('=').last().unwrap_or(s).trim();

                                // 4. Логируем расшифрованный статус
                                tracing::info!(
                                    raw = %s,
                                    state = %state,
                                    "STATUS decoded"
                                );

                                if state == "READY" {
                                    return Ok(());
                                } else {
                                    tracing::warn!(state = %state, "terminal is not READY");
                                    return Err(format!("terminal not ready: STATE={state}"));
                                }
                            }
                        }
                    }

                    // 5. Если тег 0x12 не найден — логируем все теги для отладки
                    tracing::warn!(
                        tags = ?params.iter().map(|(t, _)| format!("{:02X}", t)).collect::<Vec<_>>(),
                        "STATUS response has no 0x12 tag"
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    if is_io_err(&e) {
                        return Err(e);
                    }
                    tracing::debug!(error = %e, "STATUS read attempt failed")
                }
            }
        }

        Err("timeout waiting for STATUS response".to_string())
    }
}

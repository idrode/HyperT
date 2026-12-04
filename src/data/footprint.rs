//! Footprint chart (Vista 2) servido por el daemon externo (`--oi-source`).
//!
//! La API pública de Hyperliquid no da histórico de trades, así que el volumen
//! agresor POR NIVEL DE PRECIO solo existe si alguien lo ha ido grabando: el
//! daemon (poller + listener de `trades`) lo guarda en buckets de 1 min
//! (`footprint_1m`) y los sirve agregados a la temporalidad pedida.
//!
//! API del daemon (verificada en vivo contra el daemon real, 2026-12-03):
//!   GET /footprint?coin=BTC&interval=5m&tick=10&bars=40
//!     interval ∈ {1m, 5m, 15m, 1h} (otro → {"error": …})
//!     tick     ≥ base_tick del par; el server lo redondea HACIA ABAJO a
//!              múltiplo de base_tick (12 → 10 con base 5)
//!     bars     1..=200 (por defecto 30)
//!   → {"coin","interval","base_tick","tick","unit":"coin",
//!      "bars":[{"t","o","h","l","c","buy","sell","delta","poc","partial",
//!               "levels":[{"px","buy","sell","n"}, …]}, …]}   (bars asc)
//!   `px` de cada nivel es el BORDE INFERIOR del tramo [px, px+tick).
//!   Barras anteriores al inicio de la grabación llegan con `levels: []`.
//!   Pares sin tick configurado en el daemon → {"error": "...FOOTPRINT_TICKS"}.
//!
//! ESTRICTAMENTE OPCIONAL, como el resto del backfill: sin `--oi-source` la
//! tarea ni se lanza y la Vista 2 sigue mostrando velas como siempre.

use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;

use super::types::{DataMsg, Interval};

/// Barras pedidas al daemon: de sobra para el ancho visible (~11 columnas por
/// barra) incluso en terminales muy anchos, sin cargar de más a un teléfono.
pub const FETCH_BARS: usize = 40;
/// Ratio del desequilibrio diagonal (estándar de footprint: 3×).
pub const IMBALANCE_RATIO: f64 = 3.0;
/// Un nivel solo cuenta como desequilibrio si su volumen es al menos esta
/// fracción del nivel más cargado de la barra: sin esto, los niveles finos de
/// las mechas (0.01 contra 0) se encenderían todos.
pub const IMBALANCE_MIN_FRAC: f64 = 0.05;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQ_TIMEOUT: Duration = Duration::from_secs(8);

/// ¿Graba el daemon footprint para esta temporalidad?
pub fn supported(iv: Interval) -> bool {
    matches!(
        iv,
        Interval::M1 | Interval::M5 | Interval::M15 | Interval::H1
    )
}

/// Qué pide la Vista 2 en cada momento. `tick` es la sugerencia calculada por
/// el último frame (filas disponibles vs. rango visible): así el daemon ya
/// agrega en el servidor y la respuesta pesa ~filas×barras, no el tick base.
#[derive(Debug, Clone, PartialEq)]
pub struct FpReq {
    pub coin: String,
    pub interval: Interval,
    pub tick: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FpLevel {
    pub px: f64,
    pub buy: f64,
    pub sell: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FpBar {
    pub t_ms: u64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub buy: f64,
    pub sell: f64,
    /// Barra aún abierta (la actual).
    pub partial: bool,
    pub levels: Vec<FpLevel>,
}

impl FpBar {
    pub fn delta(&self) -> f64 {
        self.buy - self.sell
    }
    /// ¿Hay trades grabados en esta barra? (no, antes de que el daemon
    /// empezara a grabar footprint: warmup honesto, no un cero)
    pub fn has_data(&self) -> bool {
        !self.levels.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Footprint {
    pub coin: String,
    pub interval: Interval,
    pub base_tick: f64,
    /// Tick con el que vienen agregados los niveles.
    pub tick: f64,
    /// Ascendentes por tiempo.
    pub bars: Vec<FpBar>,
}

fn num(v: &Value, key: &str) -> Option<f64> {
    let f = match v.get(key)? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.parse().ok()?,
        _ => return None,
    };
    f.is_finite().then_some(f)
}

fn interval_from_api(s: &str) -> Option<Interval> {
    Interval::ALL.into_iter().find(|iv| iv.api() == s)
}

/// Parser puro de la respuesta del daemon. `Err` con el mensaje del servidor
/// si respondió `{"error": …}`, o con una descripción si el JSON no encaja.
pub fn parse(v: &Value) -> Result<Footprint, String> {
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        return Err(e.to_string());
    }
    let coin = v
        .get("coin")
        .and_then(Value::as_str)
        .ok_or("respuesta sin coin")?
        .to_string();
    let interval = v
        .get("interval")
        .and_then(Value::as_str)
        .and_then(interval_from_api)
        .ok_or("interval desconocido")?;
    let base_tick = num(v, "base_tick")
        .filter(|t| *t > 0.0)
        .ok_or("base_tick inválido")?;
    let tick = num(v, "tick").filter(|t| *t > 0.0).unwrap_or(base_tick);
    let rows = v
        .get("bars")
        .and_then(Value::as_array)
        .ok_or("respuesta sin bars")?;
    let mut bars: Vec<FpBar> = rows
        .iter()
        .filter_map(|b| {
            let t_ms = num(b, "t")? as u64;
            let (open, high, low, close) = (num(b, "o")?, num(b, "h")?, num(b, "l")?, num(b, "c")?);
            if t_ms == 0 || low <= 0.0 || high < low {
                return None;
            }
            let mut levels: Vec<FpLevel> = b
                .get("levels")
                .and_then(Value::as_array)
                .map(|ls| {
                    ls.iter()
                        .filter_map(|l| {
                            let px = num(l, "px")?;
                            let buy = num(l, "buy").unwrap_or(0.0).max(0.0);
                            let sell = num(l, "sell").unwrap_or(0.0).max(0.0);
                            (px > 0.0).then_some(FpLevel { px, buy, sell })
                        })
                        .collect()
                })
                .unwrap_or_default();
            levels.sort_by(|a, b| b.px.total_cmp(&a.px));
            // totales: los de la barra si vienen, si no la suma de niveles
            let buy = num(b, "buy").unwrap_or_else(|| levels.iter().map(|l| l.buy).sum());
            let sell = num(b, "sell").unwrap_or_else(|| levels.iter().map(|l| l.sell).sum());
            Some(FpBar {
                t_ms,
                open,
                high,
                low,
                close,
                buy,
                sell,
                partial: b.get("partial").and_then(Value::as_bool).unwrap_or(false),
                levels,
            })
        })
        .collect();
    // el contrato dice ascendente, pero no se depende de la buena fe del server
    bars.sort_by_key(|b| b.t_ms);
    Ok(Footprint {
        coin,
        interval,
        base_tick,
        tick,
        bars,
    })
}

/// Tick "redondo" (base × 1, 2, 5, 10, 20, 50…) más fino tal que el rango
/// `[lo, hi]` quepa en `rows` filas de tick. Siempre múltiplo de `base`.
pub fn nice_tick(base: f64, lo: f64, hi: f64, rows: usize) -> f64 {
    if base <= 0.0 || rows == 0 || hi.is_nan() || lo.is_nan() || hi < lo {
        return base.max(f64::MIN_POSITIVE);
    }
    let rows_for = |t: f64| ((hi / t + 1e-9).floor() - (lo / t + 1e-9).floor()) as usize + 1;
    let mut mag = 1.0;
    for _ in 0..30 {
        for m in [1.0, 2.0, 5.0] {
            let t = base * m * mag;
            if rows_for(t) <= rows {
                return t;
            }
        }
        mag *= 10.0;
    }
    base * mag
}

/// Fila re-agregada a un tick más grueso: `key` = floor(px / tick).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FpRow {
    pub key: i64,
    pub buy: f64,
    pub sell: f64,
    /// Desequilibrio diagonal comprador: buy(k) ≥ 3 × sell(k−1).
    pub buy_imb: bool,
    /// Desequilibrio diagonal vendedor: sell(k) ≥ 3 × buy(k+1).
    pub sell_imb: bool,
}

pub fn key_of(px: f64, tick: f64) -> i64 {
    (px / tick + 1e-6).floor() as i64
}

/// Re-agrega los niveles de una barra a `tick` (múltiplo del tick de origen),
/// marca desequilibrios diagonales y devuelve las filas en orden de precio
/// DESCENDENTE junto con la `key` del POC (fila de más volumen total).
pub fn rebucket(levels: &[FpLevel], tick: f64) -> (Vec<FpRow>, Option<i64>) {
    let mut rows: Vec<FpRow> = Vec::new();
    for l in levels {
        let key = key_of(l.px, tick);
        match rows.iter_mut().find(|r| r.key == key) {
            Some(r) => {
                r.buy += l.buy;
                r.sell += l.sell;
            }
            None => rows.push(FpRow {
                key,
                buy: l.buy,
                sell: l.sell,
                buy_imb: false,
                sell_imb: false,
            }),
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.key));
    let max_vol = rows.iter().fold(0.0_f64, |m, r| m.max(r.buy + r.sell));
    let min_vol = max_vol * IMBALANCE_MIN_FRAC;
    let get = |k: i64| rows.iter().find(|r| r.key == k).copied();
    let flags: Vec<(bool, bool)> = rows
        .iter()
        .map(|r| {
            // la contraparte diagonal que no existe = 0 (nadie operó ahí)
            let sell_below = get(r.key - 1).map_or(0.0, |x| x.sell);
            let buy_above = get(r.key + 1).map_or(0.0, |x| x.buy);
            (
                r.buy > 0.0 && r.buy >= min_vol && r.buy >= IMBALANCE_RATIO * sell_below,
                r.sell > 0.0 && r.sell >= min_vol && r.sell >= IMBALANCE_RATIO * buy_above,
            )
        })
        .collect();
    for (r, (b, s)) in rows.iter_mut().zip(flags) {
        r.buy_imb = b;
        r.sell_imb = s;
    }
    let poc = rows
        .iter()
        .filter(|r| r.buy + r.sell > 0.0)
        .max_by(|a, b| (a.buy + a.sell).total_cmp(&(b.buy + b.sell)))
        .map(|r| r.key);
    (rows, poc)
}

/// Cada cuánto se re-pide: la barra en curso del daemon se actualiza a
/// minuto cerrado, así que pedir más a menudo no aporta nada.
fn refresh_every(iv: Interval) -> Duration {
    match iv {
        Interval::M1 => Duration::from_secs(10),
        _ => Duration::from_secs(20),
    }
}

pub fn spawn(tx: UnboundedSender<DataMsg>, url: String, rx: watch::Receiver<Option<FpReq>>) {
    tokio::spawn(run(tx, url, rx));
}

async fn run(tx: UnboundedSender<DataMsg>, url: String, mut rx: watch::Receiver<Option<FpReq>>) {
    let Ok(http) = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQ_TIMEOUT)
        .build()
    else {
        return;
    };
    loop {
        let req = rx.borrow_and_update().clone();
        match req {
            Some(req) => {
                let res = fetch(&http, &url, &req).await;
                if tx
                    .send(DataMsg::Footprint {
                        req: req.clone(),
                        res,
                    })
                    .is_err()
                {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(refresh_every(req.interval)) => {}
                    r = rx.changed() => if r.is_err() { return },
                }
            }
            // modo velas / otra vista: no se molesta al daemon
            None => {
                if rx.changed().await.is_err() {
                    return;
                }
            }
        }
    }
}

async fn fetch(http: &reqwest::Client, url: &str, req: &FpReq) -> Result<Footprint, String> {
    let mut q: Vec<(&str, String)> = vec![
        ("coin", req.coin.clone()),
        ("interval", req.interval.api().to_string()),
        ("bars", FETCH_BARS.to_string()),
    ];
    if let Some(t) = req.tick {
        // el server redondea hacia ABAJO a múltiplo de base_tick: un 0.00999…
        // por error de coma flotante bajaría un escalón entero
        q.push(("tick", format!("{}", t * (1.0 + 1e-9))));
    }
    let resp = http
        .get(format!("{url}/footprint"))
        .query(&q)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "timeout".to_string()
            } else {
                "sin conexión".to_string()
            }
        })?;
    let v: Value = resp
        .json()
        .await
        .map_err(|_| "respuesta no JSON".to_string())?;
    parse(&v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parsea_respuesta_real_del_daemon() {
        // forma exacta capturada del daemon real (recortada)
        let v = json!({"coin": "BTC", "interval": "5m", "base_tick": 5.0, "tick": 5.0, "unit": "coin",
        "bars": [
          {"t": 1796317800000u64, "o": 53941.0, "h": 54068.0, "l": 53662.0, "c": 53777.0,
           "buy": 1.42, "sell": 0.00111, "delta": 1.41889, "poc": 54050.0, "partial": true,
           "levels": [{"px": 54060.0, "buy": 0.31191, "sell": 0.0, "n": 8},
                      {"px": 54065.0, "buy": 1.10935, "sell": 0.00111, "n": 16}]},
          {"t": 1796309100000u64, "o": 52803.0, "h": 52803.0, "l": 52158.0, "c": 52296.0,
           "buy": 0.0, "sell": 0.0, "delta": 0.0, "poc": null, "partial": false, "levels": []}
        ]});
        let fp = parse(&v).unwrap();
        assert_eq!(fp.coin, "BTC");
        assert_eq!(fp.interval, Interval::M5);
        assert_eq!(fp.base_tick, 5.0);
        // ordenadas por tiempo aunque lleguen desordenadas
        assert_eq!(fp.bars[0].t_ms, 1796309100000);
        assert!(!fp.bars[0].has_data());
        let b = &fp.bars[1];
        assert!(b.partial);
        // niveles en precio descendente
        assert_eq!(b.levels[0].px, 54065.0);
        assert!((b.delta() - 1.41889).abs() < 1e-9);
    }

    #[test]
    fn error_del_daemon_se_propaga() {
        let v = json!({"error": "?coin= ausente o sin FOOTPRINT_TICKS"});
        assert_eq!(
            parse(&v).unwrap_err(),
            "?coin= ausente o sin FOOTPRINT_TICKS"
        );
    }

    #[test]
    fn solo_temporalidades_que_graba_el_daemon() {
        assert!(supported(Interval::M1) && supported(Interval::H1));
        assert!(!supported(Interval::H4) && !supported(Interval::W1));
    }

    #[test]
    fn nice_tick_cabe_en_las_filas_y_es_multiplo_del_base() {
        // BTC base 5, rango 400 en 20 filas → 400/20 = 20 → 25 (5×5)
        let t = nice_tick(5.0, 53662.0, 54068.0, 20);
        assert_eq!(t, 25.0);
        let filas = key_of(54068.0, t) - key_of(53662.0, t) + 1;
        assert!(filas <= 20);
        // rango pequeño: el tick base basta
        assert_eq!(nice_tick(5.0, 100.0, 120.0, 20), 5.0);
        // ticks decimales sin deriva de coma flotante
        let t = nice_tick(0.005, 65.0, 65.6, 20);
        assert!((t - 0.05).abs() < 1e-12, "{t}");
    }

    #[test]
    fn rebucket_suma_niveles_y_marca_poc() {
        let lv = |px: f64, buy: f64, sell: f64| FpLevel { px, buy, sell };
        // tick 5 → 10: 100+105 se juntan, 110 aparte
        let (rows, poc) = rebucket(
            &[
                lv(110.0, 1.0, 1.0),
                lv(105.0, 2.0, 0.0),
                lv(100.0, 1.0, 3.0),
            ],
            10.0,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, 11);
        assert_eq!((rows[1].buy, rows[1].sell), (3.0, 3.0));
        assert_eq!(poc, Some(10));
    }

    #[test]
    fn desequilibrio_diagonal() {
        let lv = |px: f64, buy: f64, sell: f64| FpLevel { px, buy, sell };
        // nivel 11: buy 9 vs sell(10)=2 → 4.5× = desequilibrio comprador
        // nivel 10: sell 2 vs buy(11)=9 → no; nivel 12: sell 30 vs buy(13)=0 → sí
        let (rows, _) = rebucket(
            &[lv(12.0, 1.0, 30.0), lv(11.0, 9.0, 1.0), lv(10.0, 1.0, 2.0)],
            1.0,
        );
        let r = |k: i64| rows.iter().find(|r| r.key == k).unwrap();
        assert!(r(11).buy_imb);
        assert!(!r(10).sell_imb);
        assert!(r(12).sell_imb);
        // nivel 10: buy 1 vs sell(9)=0 → ratio sí, pero 1 < 5% de 31 → no
        assert!(!r(10).buy_imb);
    }
}

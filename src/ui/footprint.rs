//! Footprint chart de la Vista 2 (alternativa a las velas, tecla `f`).
//!
//! Cada barra es una columna de texto: marcador de vela a la izquierda
//! (┃ cuerpo, │ mecha, mismo verde/coral que las velas) y, por cada nivel de
//! precio, volumen agresor `venta│compra` en unidades del par. Las filas son
//! niveles de `tick` (re-agregado para que el rango visible quepa en el alto
//! disponible); la última fila es el delta (compra − venta) de cada barra.
//!
//! Lectura: negrita = desequilibrio diagonal 3× (compra en un nivel contra la
//! venta del nivel de debajo, y viceversa); fondo resaltado = POC (nivel de
//! más volumen de la barra). Texto puro sobre el buffer: sin raster, así que
//! no hay artefactos Kitty al abrir/cerrar modales encima.

use ratatui::prelude::*;
use ratatui::widgets::{Paragraph, Wrap};

use crate::data::footprint::{self, key_of, nice_tick, Footprint};
use crate::data::types::Interval;

use super::fmt::{fmt_px, time_label};
use super::taplot;
use super::theme;

/// Columnas por barra: marcador(1) + venta(4) + separador(1) + compra(4) + hueco(1).
pub(super) const FP_CELLS: u16 = 11;
const NUM_W: usize = 4;
/// Eje de precio a la derecha (mismo ancho que el de las velas).
const AXIS_W: u16 = 10;

pub(super) struct FpView<'a> {
    pub coin: &'a str,
    pub fp: Option<&'a Footprint>,
    pub err: Option<&'a str>,
    pub has_source: bool,
    pub interval: Interval,
    pub mouse: Option<(u16, u16)>,
}

/// Volumen compacto en ≤4 caracteres (0.31, 2.5, 340, 1.2k, 34k, 5.1M…).
pub(super) fn fmt_vol(v: f64) -> String {
    let a = v.abs();
    if a == 0.0 {
        "0".into()
    } else if a < 0.005 {
        "~0".into()
    } else if a < 0.995 {
        format!("{a:.2}")
    } else if a < 9.95 {
        format!("{a:.1}")
    } else if a < 999.5 {
        format!("{a:.0}")
    } else if a < 9_950.0 {
        format!("{:.1}k", a / 1e3)
    } else if a < 999_500.0 {
        format!("{:.0}k", a / 1e3)
    } else if a < 9.95e6 {
        format!("{:.1}M", a / 1e6)
    } else if a < 999.5e6 {
        format!("{:.0}M", a / 1e6)
    } else {
        format!("{:.1}B", a / 1e9)
    }
}

fn fmt_tick(t: f64) -> String {
    let s = format!("{t:.10}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Dibuja el footprint en `area`. Devuelve el tick sugerido para la próxima
/// petición al daemon (o None si no se llegó a pintar nada).
pub(super) fn draw(f: &mut Frame, v: FpView, area: Rect) -> Option<f64> {
    let tr = crate::i18n::t();
    let title = format!(" Footprint {}{}", v.interval.label(), tr.pr_fp_keys);
    let msg = |f: &mut Frame, text: String| {
        f.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: true })
                .block(theme::block().title(title.clone())),
            area,
        );
    };
    if !v.has_source {
        msg(f, tr.pr_fp_no_source.to_string());
        return None;
    }
    if !footprint::supported(v.interval) {
        msg(f, tr.pr_fp_bad_tf.to_string());
        return None;
    }
    let Some(fp) = v.fp.filter(|fp| !fp.bars.is_empty()) else {
        msg(
            f,
            match v.err {
                Some(e) => format!("{}{e}", tr.pr_fp_daemon),
                None => tr.pr_fp_loading.to_string(),
            },
        );
        return None;
    };

    let inner = theme::block().inner(area);
    if inner.width < AXIS_W + 2 * FP_CELLS || inner.height < 4 {
        msg(f, String::new());
        return None;
    }
    // última fila: delta por barra
    let chart = Rect::new(inner.x, inner.y, inner.width - AXIS_W, inner.height - 1);
    let axis = Rect::new(chart.right(), inner.y, AXIS_W, chart.height);
    let foot_y = inner.bottom() - 1;

    let n_vis = (chart.width / FP_CELLS).max(1) as usize;
    let vis = &fp.bars[fp.bars.len().saturating_sub(n_vis)..];
    // rango vertical: el de las barras CON niveles grabados. Las anteriores a
    // la grabación solo aportan su mecha (se recorta si se sale), porque si
    // no, en 1h unas pocas barras útiles quedan aplastadas en 4-5 filas
    let ranged: Vec<&footprint::FpBar> = if vis.iter().any(|b| b.has_data()) {
        vis.iter().filter(|b| b.has_data()).collect()
    } else {
        vis.iter().collect()
    };
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for b in ranged {
        lo = lo.min(b.low);
        hi = hi.max(b.high);
    }
    let rows = chart.height as usize;
    let want = nice_tick(fp.base_tick, lo, hi, rows);
    // los niveles ya vienen agregados a fp.tick: solo se puede engrosar, y a
    // múltiplos suyos (la siguiente petición ya traerá `want` del servidor)
    let tick = if want <= fp.tick * (1.0 + 1e-9) {
        fp.tick
    } else {
        fp.tick * (want / fp.tick - 1e-9).ceil()
    };
    let (k_hi, k_lo) = (key_of(hi, tick), key_of(lo, tick));
    let nrows = (k_hi - k_lo + 1).max(1) as usize;
    let last = vis.last().expect("vis no vacío");
    // fila 0 = key k_top; centrado vertical si sobra alto, y si no cabe (tick
    // de datos más fino que el deseado) se centra en el último cierre
    let k_top = if nrows <= rows {
        k_hi + ((rows - nrows) / 2) as i64
    } else {
        (key_of(last.close, tick) + (rows / 2) as i64).min(k_hi)
    };
    let row_of = |k: i64| -> Option<u16> {
        let y = k_top - k;
        (0..rows as i64).contains(&y).then_some(y as u16)
    };

    let hover = taplot::hover_idx(v.mouse, area, AXIS_W, FP_CELLS, vis.len());
    let mut block = theme::block().title(format!(
        " Footprint {} ×{} · tick {} · {}{}{}",
        v.interval.label(),
        vis.len(),
        fmt_tick(tick),
        tr.pr_fp_vol_in,
        v.coin,
        tr.pr_fp_keys,
    ));
    block = block.title_bottom(match hover.map(|i| &vis[i]) {
        Some(b) if b.has_data() => {
            let d = b.delta();
            let dc = if d >= 0.0 {
                theme::c().positive
            } else {
                theme::c().negative
            };
            let dim = |s: String| Span::styled(s, Style::new().fg(theme::c().muted));
            let mut spans = vec![
                dim(format!(" {} · ", time_label(b.t_ms + v.interval.ms()))),
                Span::styled(
                    format!("▲{}", fmt_vol(b.buy)),
                    Style::new().fg(theme::c().positive),
                ),
                dim(" ".into()),
                Span::styled(
                    format!("▼{}", fmt_vol(b.sell)),
                    Style::new().fg(theme::c().negative),
                ),
                dim(" · Δ ".into()),
                Span::styled(
                    format!("{}{}", if d >= 0.0 { "+" } else { "-" }, fmt_vol(d)),
                    Style::new().fg(dc).add_modifier(Modifier::BOLD),
                ),
            ];
            if let (_, Some(poc)) = footprint::rebucket(&b.levels, tick) {
                spans.push(dim(format!(" · POC {}", fmt_px(poc as f64 * tick))));
            }
            if b.partial {
                spans.push(dim(tr.pr_fp_live.to_string()));
            }
            spans.push(dim(" ".into()));
            Line::from(spans)
        }
        Some(b) => Line::from(Span::styled(
            format!(
                " {}{} ",
                time_label(b.t_ms + v.interval.ms()),
                tr.pr_fp_no_trades
            ),
            Style::new().fg(theme::c().muted),
        )),
        None => Line::from(Span::styled(
            tr.pr_fp_legend,
            Style::new().fg(theme::c().muted),
        )),
    });
    // error puntual del daemon con datos aún válidos: se avisa, no se oculta
    if let Some(e) = v.err {
        block = block.title(
            Line::from(Span::styled(
                format!(" {}{e} ", tr.pr_fp_daemon),
                Style::new().fg(theme::c().accent_amber),
            ))
            .right_aligned(),
        );
    }
    f.render_widget(block, area);

    let buf = f.buffer_mut();
    let put = |buf: &mut Buffer, x: u16, y: u16, s: &str, st: Style| {
        for (j, ch) in s.chars().enumerate() {
            let cx = x + j as u16;
            if cx < chart.right() {
                buf[(cx, y)].set_char(ch).set_style(st);
            }
        }
    };
    for (i, b) in vis.iter().enumerate() {
        let x0 = chart.x + i as u16 * FP_CELLS;
        let hov = hover == Some(i);
        let up = b.close >= b.open;
        let ccol = match (up, hov) {
            (true, false) => theme::c().candle_up,
            (false, false) => theme::c().candle_down,
            (true, true) => theme::c().candle_up_hi,
            (false, true) => theme::c().candle_down_hi,
        };
        // marcador de vela: el tramo [k·tick, (k+1)·tick) toca cuerpo o mecha
        let (b_lo, b_hi) = (b.open.min(b.close), b.open.max(b.close));
        for y in 0..rows as u16 {
            let k = k_top - y as i64;
            let (band_lo, band_hi) = (k as f64 * tick, (k + 1) as f64 * tick);
            let touches = |a: f64, z: f64| band_lo <= z && band_hi > a;
            let sym = if touches(b_lo, b_hi) {
                "┃"
            } else if touches(b.low, b.high) {
                "│"
            } else {
                continue;
            };
            buf[(x0, chart.y + y)].set_symbol(sym).set_fg(ccol);
        }

        let (lv, poc) = footprint::rebucket(&b.levels, tick);
        for r in &lv {
            let Some(y) = row_of(r.key) else { continue };
            let y = chart.y + y;
            let mut base = Style::new();
            if poc == Some(r.key) {
                base = base
                    .bg(theme::c().selection_bg)
                    .add_modifier(Modifier::BOLD);
                for cx in x0 + 1..x0 + FP_CELLS - 1 {
                    if cx < chart.right() {
                        buf[(cx, y)].set_char(' ').set_style(base);
                    }
                }
            }
            let side = |v: f64, imb: bool, full: Color, dim: Color| {
                if imb {
                    base.fg(full).add_modifier(Modifier::BOLD)
                } else if v == 0.0 {
                    base.fg(theme::c().no_data)
                } else {
                    base.fg(dim)
                }
            };
            let s_sell = format!("{:>w$}", fmt_vol(r.sell), w = NUM_W);
            let s_buy = format!("{:<w$}", fmt_vol(r.buy), w = NUM_W);
            put(
                buf,
                x0 + 1,
                y,
                &s_sell,
                side(
                    r.sell,
                    r.sell_imb,
                    theme::c().negative,
                    theme::c().negative_dim,
                ),
            );
            put(buf, x0 + 1 + NUM_W as u16, y, "│", base.fg(theme::c().grid));
            put(
                buf,
                x0 + 2 + NUM_W as u16,
                y,
                &s_buy,
                side(
                    r.buy,
                    r.buy_imb,
                    theme::c().positive,
                    theme::c().positive_dim,
                ),
            );
        }

        // delta de la barra en la fila inferior
        let (txt, st) = if b.has_data() {
            let d = b.delta();
            let c = if d >= 0.0 {
                theme::c().positive
            } else {
                theme::c().negative
            };
            (
                format!("Δ{}{}", if d >= 0.0 { "+" } else { "-" }, fmt_vol(d)),
                Style::new().fg(c).add_modifier(Modifier::BOLD),
            )
        } else {
            ("—".to_string(), Style::new().fg(theme::c().muted))
        };
        let w = (FP_CELLS - 1) as usize;
        let txt = format!("{txt:^w$}");
        for (j, ch) in txt.chars().take(w).enumerate() {
            buf[(x0 + j as u16, foot_y)].set_char(ch).set_style(st);
        }
    }

    // eje de precio: un label cada 2 filas + último cierre resaltado
    let h = axis.height as usize;
    let mut labels: Vec<Line> = vec![Line::raw(""); h];
    for (y, lab) in labels.iter_mut().enumerate().step_by(2) {
        let k = k_top - y as i64;
        *lab = Line::from(Span::styled(
            fmt_px(k as f64 * tick),
            Style::new().fg(theme::c().muted),
        ));
    }
    if let Some(y) = row_of(key_of(last.close, tick)) {
        let c = if last.close >= last.open {
            theme::c().candle_up
        } else {
            theme::c().candle_down
        };
        labels[y as usize] = Line::from(Span::styled(
            format!("▶{}", fmt_px(last.close)),
            Style::new().fg(c).add_modifier(Modifier::BOLD),
        ));
    }
    f.render_widget(Paragraph::new(labels), axis);
    Some(want)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::footprint::{FpBar, FpLevel};
    use ratatui::backend::TestBackend;

    #[test]
    fn fmt_vol_cabe_en_cuatro() {
        for v in [
            0.0, 0.003, 0.31, 2.46, 340.0, 999.4, 1234.0, 34_000.0, 999_000.0, 5.1e6, 4.2e8, 3e9,
        ] {
            let s = fmt_vol(v);
            assert!(s.chars().count() <= 4, "{v} → {s}");
        }
        assert_eq!(fmt_vol(1234.0), "1.2k");
        assert_eq!(fmt_vol(0.31191), "0.31");
    }

    fn bar(t: u64, o: f64, c: f64, levels: Vec<FpLevel>) -> FpBar {
        FpBar {
            t_ms: t,
            open: o,
            high: o.max(c) + 2.0,
            low: o.min(c) - 2.0,
            close: c,
            buy: levels.iter().map(|l| l.buy).sum(),
            sell: levels.iter().map(|l| l.sell).sum(),
            partial: false,
            levels,
        }
    }

    fn render(v: FpView) -> (String, Option<f64>) {
        let mut term = ratatui::Terminal::new(TestBackend::new(80, 20)).unwrap();
        let mut hint = None;
        term.draw(|f| hint = draw(f, v, f.area())).unwrap();
        let buf = term.backend().buffer().clone();
        let mut s = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        (s, hint)
    }

    fn view<'a>(fp: Option<&'a Footprint>, has_source: bool, iv: Interval) -> FpView<'a> {
        FpView {
            coin: "BTC",
            fp,
            err: None,
            has_source,
            interval: iv,
            mouse: None,
        }
    }

    #[test]
    fn sin_daemon_lo_explica_en_vez_de_cargar() {
        let _g = theme::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (s, hint) = render(view(None, false, Interval::M5));
        assert!(hint.is_none());
        assert!(s.contains("--oi-source"), "{s}");
    }

    #[test]
    fn temporalidad_no_grabada_lo_explica() {
        let _g = theme::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (s, hint) = render(view(None, true, Interval::H4));
        assert!(hint.is_none());
        assert!(s.contains("1m / 5m / 15m / 1h"), "{s}");
    }

    #[test]
    fn pinta_niveles_delta_y_barras_sin_datos() {
        let _g = theme::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lv = |px: f64, buy: f64, sell: f64| FpLevel { px, buy, sell };
        let fp = Footprint {
            coin: "BTC".into(),
            interval: Interval::M5,
            base_tick: 1.0,
            tick: 1.0,
            bars: vec![
                // anterior a la grabación: sin niveles → "—", nunca un 0
                bar(1_000, 100.0, 101.0, vec![]),
                bar(
                    2_000,
                    101.0,
                    103.0,
                    vec![
                        lv(103.0, 340.0, 12.0),
                        lv(102.0, 5.0, 1.0),
                        lv(101.0, 2.0, 7.0),
                    ],
                ),
            ],
        };
        let (s, hint) = render(view(Some(&fp), true, Interval::M5));
        assert_eq!(hint, Some(1.0));
        assert!(s.contains("12│340"), "{s}");
        assert!(s.contains("Δ+327"), "{s}");
        assert!(s.contains('—'), "{s}");
        assert!(s.contains("tick 1"), "{s}");
    }
}

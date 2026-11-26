use crate::ipynb::{CellOutput, MimeBundle, TableOutputData};
use base64::Engine as _;
use gpui::{
    AnyElement, App, Font, FontWeight, Hsla, Image, ImageFormat, IntoElement, ParentElement,
    Pixels, SharedString, Styled, StyledImage as _, StyledText, TextRun, div, img, px,
};
use std::sync::Arc;
use theme::ActiveTheme as _;
use ui::{Label, LabelSize, h_flex, prelude::*, v_flex};

const MAX_DISPLAY_TEXT_BYTES: usize = 32_768;

pub fn render_outputs_list(
    cell_id: &str,
    outputs: &[CellOutput],
    font: &Font,
    font_size: Pixels,
    cx: &App,
) -> AnyElement {
    let mut container = v_flex().w_full().gap_2();

    // Coalesce consecutive stream outputs of the same stream name so real-time print() loops
    // render as a single unified terminal block rather than one box per line.
    let mut idx = 0;
    while idx < outputs.len() {
        match &outputs[idx] {
            CellOutput::Stream { name, text } => {
                let stream_name = name.as_str();
                let mut combined = text.as_str().to_string();
                let mut next_idx = idx + 1;
                while next_idx < outputs.len() {
                    if let CellOutput::Stream {
                        name: next_name,
                        text: next_text,
                    } = &outputs[next_idx]
                        && next_name == stream_name
                    {
                        if combined.len() < MAX_DISPLAY_TEXT_BYTES {
                            combined.push_str(next_text.as_str());
                        }
                        next_idx += 1;
                    } else {
                        break;
                    }
                }
                container = container.child(render_stream_block(
                    stream_name == "stderr",
                    &combined,
                    font,
                    font_size,
                    cx,
                ));
                idx = next_idx;
            }
            CellOutput::DisplayData { data, .. } => {
                container = container.child(render_mime_bundle(
                    cell_id,
                    idx,
                    None,
                    data,
                    font,
                    font_size,
                    cx,
                ));
                idx += 1;
            }
            CellOutput::ExecuteResult {
                execution_count,
                data,
                ..
            } => {
                container = container.child(render_mime_bundle(
                    cell_id,
                    idx,
                    *execution_count,
                    data,
                    font,
                    font_size,
                    cx,
                ));
                idx += 1;
            }
            CellOutput::Error {
                ename,
                evalue,
                traceback,
            } => {
                container =
                    container.child(render_error_card(ename, evalue, traceback, font, font_size, cx));
                idx += 1;
            }
        }
    }

    container.into_any_element()
}

fn render_stream_block(
    is_stderr: bool,
    text: &str,
    font: &Font,
    font_size: Pixels,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let colors = theme.colors();
    let status = theme.status();
    let default_color = if is_stderr {
        status.error
    } else {
        colors.terminal_foreground
    };

    let bg = if is_stderr {
        status.error_background
    } else {
        colors.editor_background
    };

    let trimmed = truncate_utf8(text.trim_end_matches('\n'), MAX_DISPLAY_TEXT_BYTES);
    let styled = parse_ansi_styled_text(trimmed, font, default_color, cx);

    div()
        .w_full()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(bg)
        .border_1()
        .border_color(if is_stderr {
            status.error_border
        } else {
            colors.border_variant
        })
        .font(font.clone())
        .text_size(font_size)
        .overflow_x_hidden()
        .child(styled)
        .into_any_element()
}

fn render_mime_bundle(
    cell_id: &str,
    output_ix: usize,
    execution_count: Option<u64>,
    bundle: &MimeBundle,
    font: &Font,
    font_size: Pixels,
    cx: &App,
) -> AnyElement {
    // 1. Structured interactive DataFrame table (pandas / polars)
    if let Some(table) = bundle.get_table() {
        return render_dataframe_table(&table, font, font_size, cx);
    }

    // 2. Raster images (matplotlib PNG/JPEG/WebP/GIF, PIL Image, etc.)
    for (mime, format) in [
        ("image/png", ImageFormat::Png),
        ("image/jpeg", ImageFormat::Jpeg),
        ("image/webp", ImageFormat::Webp),
        ("image/gif", ImageFormat::Gif),
    ] {
        if let Some(b64) = bundle.get_text(mime) {
            let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&cleaned) {
                let image = Arc::new(Image::from_bytes(format, bytes));
                let colors = cx.theme().colors();
                return div()
                    .id(SharedString::from(format!("nb-img-{cell_id}-{output_ix}")))
                    .w_full()
                    .p_2()
                    .rounded_md()
                    .bg(gpui::white())
                    .border_1()
                    .border_color(colors.border_variant)
                    .child(img(image).max_w(px(880.0)).max_h(px(620.0)).object_fit(gpui::ObjectFit::Contain))
                    .into_any_element();
            }
        }
    }

    // 3. Vector SVG outputs
    if let Some(svg_text) = bundle.get_text("image/svg+xml") {
        let image = Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            svg_text.into_bytes(),
        ));
        let colors = cx.theme().colors();
        return div()
            .w_full()
            .p_2()
            .rounded_md()
            .bg(gpui::white())
            .border_1()
            .border_color(colors.border_variant)
            .child(img(image).max_w(px(880.0)).max_h(px(620.0)).object_fit(gpui::ObjectFit::Contain))
            .into_any_element();
    }

    // 4. Plain text / Markdown / JSON / LaTeX fallback
    let text = bundle
        .get_text("text/markdown")
        .or_else(|| bundle.get_text("text/latex"))
        .or_else(|| bundle.get_text("text/plain"))
        .or_else(|| bundle.get_text("application/json"))
        .or_else(|| bundle.get_text("text/html"))
        .unwrap_or_default();

    let colors = cx.theme().colors();
    let trimmed = truncate_utf8(&text, MAX_DISPLAY_TEXT_BYTES);
    let styled = parse_ansi_styled_text(trimmed, font, colors.editor_foreground, cx);

    h_flex()
        .w_full()
        .items_start()
        .gap_2()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(colors.surface_background)
        .border_1()
        .border_color(colors.border_variant)
        .when_some(execution_count, |this, count| {
            this.child(
                Label::new(format!("Out[{count}]:"))
                    .size(LabelSize::XSmall)
                    .color(Color::Accent),
            )
        })
        .child(
            div()
                .flex_1()
                .font(font.clone())
                .text_size(font_size)
                .overflow_x_hidden()
                .child(styled),
        )
        .into_any_element()
}

fn render_dataframe_table(
    table: &TableOutputData,
    font: &Font,
    font_size: Pixels,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    let border = colors.border_variant;
    let header_bg = colors.toolbar_background;
    let stripe_bg = colors.surface_background;
    let row_bg = colors.editor_background;

    let label = if table.type_label.is_empty() {
        "DataFrame"
    } else {
        table.type_label.as_str()
    };

    let mut header_row = h_flex()
        .w_full()
        .bg(header_bg)
        .border_b_1()
        .border_color(border)
        .py_1()
        .child(
            div()
                .w(px(64.0))
                .flex_shrink_0()
                .px_2()
                .text_color(colors.text_muted)
                .child("#"),
        );

    for (col_ix, col_name) in table.columns.iter().enumerate() {
        let dtype = table
            .dtypes
            .get(col_ix)
            .map(String::as_str)
            .unwrap_or_default();
        header_row = header_row.child(
            v_flex()
                .w(px(148.0))
                .flex_shrink_0()
                .px_2()
                .border_l_1()
                .border_color(border)
                .overflow_hidden()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(col_name.clone()),
                )
                .when(!dtype.is_empty(), |this| {
                    this.child(
                        Label::new(dtype.to_string())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                }),
        );
    }

    let mut body = v_flex().w_full().font(font.clone()).text_size(font_size);
    body = body.child(header_row);

    for (row_ix, row_vals) in table.rows.iter().enumerate() {
        let index_label = table
            .index
            .get(row_ix)
            .cloned()
            .unwrap_or_else(|| row_ix.to_string());
        let bg = if row_ix % 2 == 1 { stripe_bg } else { row_bg };
        let mut row_el = h_flex()
            .w_full()
            .bg(bg)
            .border_b_1()
            .border_color(border)
            .py_0p5()
            .child(
                div()
                    .w(px(64.0))
                    .flex_shrink_0()
                    .px_2()
                    .text_color(colors.text_muted)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(index_label),
            );
        for col_ix in 0..table.columns.len() {
            let cell_val = row_vals.get(col_ix).cloned().unwrap_or_default();
            row_el = row_el.child(
                div()
                    .w(px(148.0))
                    .flex_shrink_0()
                    .px_2()
                    .border_l_1()
                    .border_color(border)
                    .text_color(colors.editor_foreground)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(cell_val),
            );
        }
        body = body.child(row_el);
    }

    let footer_text = if table.truncated {
        format!(
            "{label} • showing {} of {} rows × {} of {} columns",
            table.rows.len(),
            table.total_rows,
            table.columns.len(),
            table.total_cols
        )
    } else {
        format!("{label} • {} rows × {} columns", table.total_rows, table.total_cols)
    };

    v_flex()
        .w_full()
        .rounded_md()
        .border_1()
        .border_color(border)
        .overflow_hidden()
        .child(body)
        .child(
            h_flex()
                .w_full()
                .px_3()
                .py_1()
                .bg(header_bg)
                .child(Label::new(footer_text).size(LabelSize::XSmall).color(Color::Muted)),
        )
        .into_any_element()
}

fn render_error_card(
    ename: &str,
    evalue: &str,
    traceback: &[String],
    font: &Font,
    font_size: Pixels,
    cx: &App,
) -> AnyElement {
    let status = cx.theme().status();
    let colors = cx.theme().colors();
    let header = if evalue.is_empty() {
        ename.to_string()
    } else {
        format!("{ename}: {evalue}")
    };
    let joined_tb = traceback.join("\n");
    let trimmed_tb = truncate_utf8(&joined_tb, MAX_DISPLAY_TEXT_BYTES);
    let styled_tb = parse_ansi_styled_text(trimmed_tb, font, colors.editor_foreground, cx);

    v_flex()
        .w_full()
        .rounded_md()
        .bg(status.error_background)
        .border_1()
        .border_l_4()
        .border_color(status.error)
        .px_3()
        .py_2()
        .gap_1p5()
        .child(
            div()
                .font_weight(FontWeight::BOLD)
                .text_color(status.error)
                .child(header),
        )
        .when(!traceback.is_empty(), |this| {
            this.child(
                div()
                    .w_full()
                    .font(font.clone())
                    .text_size(font_size)
                    .overflow_x_hidden()
                    .child(styled_tb),
            )
        })
        .into_any_element()
}

fn parse_ansi_styled_text(text: &str, font: &Font, default_color: Hsla, cx: &App) -> StyledText {
    let colors = cx.theme().colors();
    let mut plain = String::with_capacity(text.len());
    let mut runs: Vec<TextRun> = Vec::new();
    let mut current_color = default_color;
    let mut current_weight = font.weight;

    let bytes = text.as_bytes();
    let mut i = 0;
    let mut segment_start = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if plain.len() > segment_start {
                let mut run_font = font.clone();
                run_font.weight = current_weight;
                runs.push(TextRun {
                    len: plain.len() - segment_start,
                    font: run_font,
                    color: current_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
            i += 2;
            let code_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'm' {
                let params = &text[code_start..i];
                for part in params.split(';') {
                    match part {
                        "" | "0" => {
                            current_color = default_color;
                            current_weight = font.weight;
                        }
                        "1" => current_weight = FontWeight::BOLD,
                        "22" => current_weight = font.weight,
                        "30" => current_color = colors.terminal_ansi_black,
                        "31" | "91" => current_color = colors.terminal_ansi_red,
                        "32" | "92" => current_color = colors.terminal_ansi_green,
                        "33" | "93" => current_color = colors.terminal_ansi_yellow,
                        "34" | "94" => current_color = colors.terminal_ansi_blue,
                        "35" | "95" => current_color = colors.terminal_ansi_magenta,
                        "36" | "96" => current_color = colors.terminal_ansi_cyan,
                        "37" | "97" => current_color = colors.terminal_ansi_white,
                        "39" => current_color = default_color,
                        _ => {}
                    }
                }
            }
            if i < bytes.len() {
                i += 1;
            }
            segment_start = plain.len();
        } else {
            let ch = text[i..].chars().next().unwrap_or(' ');
            plain.push(ch);
            i += ch.len_utf8();
        }
    }

    if plain.len() > segment_start {
        let mut run_font = font.clone();
        run_font.weight = current_weight;
        runs.push(TextRun {
            len: plain.len() - segment_start,
            font: run_font,
            color: current_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }

    StyledText::new(SharedString::from(plain)).with_runs(runs)
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

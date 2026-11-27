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

pub fn extract_outputs_plain_text(outputs: &[CellOutput]) -> String {
    let mut out = String::new();
    for output in outputs {
        match output {
            CellOutput::Stream { text, .. } => {
                out.push_str(text.as_str());
            }
            CellOutput::DisplayData { data, .. } | CellOutput::ExecuteResult { data, .. } => {
                if let Some(table) = data.get_table() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&table.columns.join("\t"));
                    out.push('\n');
                    for row in &table.rows {
                        out.push_str(&row.join("\t"));
                        out.push('\n');
                    }
                } else if let Some(text) = data
                    .get_text("text/plain")
                    .or_else(|| data.get_text("text/markdown"))
                    .or_else(|| data.get_text("application/json"))
                {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&text);
                    out.push('\n');
                }
            }
            CellOutput::Error {
                ename,
                evalue,
                traceback,
            } => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if traceback.is_empty() {
                    out.push_str(&format!("{ename}: {evalue}\n"));
                } else {
                    out.push_str(&traceback.join("\n"));
                    out.push('\n');
                }
            }
        }
    }
    out.trim_end_matches('\n').to_string()
}

pub fn render_outputs_list(
    cell_id: &str,
    outputs: &[CellOutput],
    font: &Font,
    font_size: Pixels,
    cx: &App,
) -> AnyElement {
    let mut container = v_flex().w_full().gap_2();

    // Coalesce consecutive stream outputs of the same stream name so streaming print()
    // renders cleanly as one continuous block.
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
                    cell_id, idx, data, font, font_size, cx,
                ));
                idx += 1;
            }
            CellOutput::ExecuteResult { data, .. } => {
                container = container.child(render_mime_bundle(
                    cell_id, idx, data, font, font_size, cx,
                ));
                idx += 1;
            }
            CellOutput::Error {
                ename,
                evalue,
                traceback,
            } => {
                container = container.child(render_colab_error(
                    ename, evalue, traceback, font, font_size, cx,
                ));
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
    let default_color = if is_stderr {
        theme.status().error
    } else {
        theme.colors().editor_foreground
    };

    let trimmed = truncate_utf8(text.trim_end_matches('\n'), MAX_DISPLAY_TEXT_BYTES);
    let styled = parse_ansi_styled_text(trimmed, font, default_color, cx);

    // Intentionally transparent so glass themes shine through the attached output tray.
    div()
        .w_full()
        .font(font.clone())
        .text_size(font_size)
        .overflow_x_hidden()
        .child(styled)
        .into_any_element()
}

fn render_mime_bundle(
    cell_id: &str,
    output_ix: usize,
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
                let border = cx.theme().colors().border_variant;
                return div()
                    .id(SharedString::from(format!("nb-img-{cell_id}-{output_ix}")))
                    .p_2()
                    .rounded_md()
                    .bg(gpui::white())
                    .border_1()
                    .border_color(border)
                    .child(
                        img(image)
                            .max_w(px(920.0))
                            .max_h(px(620.0))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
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
        let border = cx.theme().colors().border_variant;
        return div()
            .p_2()
            .rounded_md()
            .bg(gpui::white())
            .border_1()
            .border_color(border)
            .child(
                img(image)
                    .max_w(px(920.0))
                    .max_h(px(620.0))
                    .object_fit(gpui::ObjectFit::Contain),
            )
            .into_any_element();
    }

    // 4. Plain text / Markdown / JSON / LaTeX fallback (transparent, no nested box)
    let text = bundle
        .get_text("text/markdown")
        .or_else(|| bundle.get_text("text/latex"))
        .or_else(|| bundle.get_text("text/plain"))
        .or_else(|| bundle.get_text("application/json"))
        .or_else(|| bundle.get_text("text/html"))
        .unwrap_or_default();

    let default_color = cx.theme().colors().editor_foreground;
    let trimmed = truncate_utf8(&text, MAX_DISPLAY_TEXT_BYTES);
    let styled = parse_ansi_styled_text(trimmed, font, default_color, cx);

    div()
        .w_full()
        .font(font.clone())
        .text_size(font_size)
        .overflow_x_hidden()
        .child(styled)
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
    let header_bg = colors.surface_background.opacity(0.65);
    let stripe_bg = colors.surface_background.opacity(0.3);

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
        let mut row_el = h_flex()
            .w_full()
            .when(row_ix % 2 == 1, |this| this.bg(stripe_bg))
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

/// Renders Colab-style clean error tracebacks directly inside the transparent output tray
/// (no heavy red filled background box; syntax-colored File/line headers and red exception/caret).
fn render_colab_error(
    ename: &str,
    evalue: &str,
    traceback: &[String],
    font: &Font,
    font_size: Pixels,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let colors = theme.colors();
    let error_color = theme.status().error;
    let file_color = colors.terminal_ansi_cyan;
    let muted_color = colors.text_muted;
    let fg_color = colors.editor_foreground;

    let mut lines_col = v_flex()
        .w_full()
        .gap_0p5()
        .font(font.clone())
        .text_size(font_size);

    if traceback.is_empty() {
        let header = if evalue.is_empty() {
            ename.to_string()
        } else {
            format!("{ename}: {evalue}")
        };
        lines_col = lines_col.child(
            div()
                .text_color(error_color)
                .font_weight(FontWeight::MEDIUM)
                .child(header),
        );
    } else {
        let joined = traceback.join("\n");
        let trimmed = truncate_utf8(&joined, MAX_DISPLAY_TEXT_BYTES);
        for raw_line in trimmed.lines() {
            let line_str = raw_line.trim_end_matches('\r');
            if line_str.contains('\x1b') {
                let styled = parse_ansi_styled_text(line_str, font, fg_color, cx);
                lines_col = lines_col.child(div().w_full().overflow_x_hidden().child(styled));
                continue;
            }

            let trimmed_start = line_str.trim_start();
            if trimmed_start.starts_with("File \"") {
                lines_col = lines_col.child(render_traceback_file_line(
                    line_str,
                    font,
                    muted_color,
                    file_color,
                    fg_color,
                ));
            } else if trimmed_start.starts_with("Traceback ") {
                lines_col = lines_col.child(
                    div()
                        .text_color(muted_color)
                        .child(line_str.to_string()),
                );
            } else if (!ename.is_empty() && trimmed_start.starts_with(ename))
                || trimmed_start.chars().all(|c| c == '^' || c == '~' || c == ' ')
            {
                let styled = render_exception_line(line_str, ename, font, error_color, fg_color);
                lines_col = lines_col.child(div().w_full().overflow_x_hidden().child(styled));
            } else {
                // Offending source line highlighted softly in error color just like Colab
                lines_col = lines_col.child(
                    div()
                        .w_full()
                        .overflow_x_hidden()
                        .text_color(error_color)
                        .child(line_str.to_string()),
                );
            }
        }
    }

    lines_col.into_any_element()
}

fn render_traceback_file_line(
    line: &str,
    font: &Font,
    muted: Hsla,
    file_color: Hsla,
    fg: Hsla,
) -> StyledText {
    let mut runs = Vec::new();
    if let Some(first_quote) = line.find('"')
        && let Some(rel_end) = line[first_quote + 1..].find('"')
    {
        let second_quote = first_quote + 1 + rel_end;
        if first_quote > 0 {
            runs.push(TextRun {
                len: first_quote,
                font: font.clone(),
                color: muted,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
        runs.push(TextRun {
            len: second_quote + 1 - first_quote,
            font: font.clone(),
            color: file_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
        if second_quote + 1 < line.len() {
            runs.push(TextRun {
                len: line.len() - (second_quote + 1),
                font: font.clone(),
                color: fg,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
    } else {
        runs.push(TextRun {
            len: line.len(),
            font: font.clone(),
            color: muted,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    StyledText::new(SharedString::from(line.to_string())).with_runs(runs)
}

fn render_exception_line(
    line: &str,
    ename: &str,
    font: &Font,
    error_color: Hsla,
    fg_color: Hsla,
) -> StyledText {
    let mut runs = Vec::new();
    if !ename.is_empty()
        && let Some(colon_ix) = line.find(':')
        && line[..colon_ix].trim() == ename
    {
        let mut bold_font = font.clone();
        bold_font.weight = FontWeight::SEMIBOLD;
        runs.push(TextRun {
            len: colon_ix + 1,
            font: bold_font,
            color: error_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
        if colon_ix + 1 < line.len() {
            runs.push(TextRun {
                len: line.len() - (colon_ix + 1),
                font: font.clone(),
                color: fg_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
    } else {
        runs.push(TextRun {
            len: line.len(),
            font: font.clone(),
            color: error_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    StyledText::new(SharedString::from(line.to_string())).with_runs(runs)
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

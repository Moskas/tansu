use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Widget};

use super::text::display_width;
use crate::action::Action;
use crate::app::App;

/// Rows inside the frame below the bindings: a blank line and the key hints.
const FOOTER_ROWS: u16 = 2;

/// The bindings listed, as `(keys, description)`. Bindings to command lines come first:
/// they are the user's own.
fn rows(app: &App) -> Vec<(String, String)> {
  let mut rows: Vec<(String, String)> = app
    .keymap
    .line_bindings()
    .into_iter()
    .map(|(keys, line)| (keys, app.line_description(&line)))
    .collect();
  rows.extend(Action::ALL.iter().filter_map(|&a| {
    let keys = app.keymap.keys_for(a);
    (!keys.is_empty()).then(|| (keys.join(" "), a.description().to_string()))
  }));
  rows
}

/// Size and position of the popup for `count` bindings on a screen `area`.
fn popup_area(area: Rect, width: usize, count: usize) -> Rect {
  let width = (width as u16).min(area.width);
  let height = (count as u16)
    .saturating_add(FOOTER_ROWS + 2)
    .min(area.height);
  Rect::new(
    area.x + (area.width - width) / 2,
    area.y + (area.height - height) / 2,
    width,
    height,
  )
}

/// How many bindings fit in the popup on a screen `height` rows tall, given `count` of them.
fn visible_rows(height: u16, count: usize) -> usize {
  let popup = (count as u16).saturating_add(FOOTER_ROWS + 2).min(height);
  popup.saturating_sub(FOOTER_ROWS + 2) as usize
}

/// How many bindings fit in the popup on a screen `height` rows tall.
pub fn page_rows(app: &App, height: u16) -> usize {
  visible_rows(height, rows(app).len())
}

/// The furthest the list scrolls on a screen `height` rows tall.
pub fn max_scroll(app: &App, height: u16) -> usize {
  let count = rows(app).len();
  count.saturating_sub(visible_rows(height, count))
}

/// Centered overlay listing the current bindings (generated from the keymap). It scrolls by
/// `app.help_scroll` when they do not fit.
pub fn render(buf: &mut Buffer, area: Rect, app: &App) {
  let theme = &app.config.theme;
  let rows = rows(app);
  let key_w = rows
    .iter()
    .map(|(k, _)| display_width(k))
    .max()
    .unwrap_or(0);
  let desc_w = rows
    .iter()
    .map(|(_, d)| display_width(d))
    .max()
    .unwrap_or(0);

  let visible = visible_rows(area.height, rows.len());
  let max_scroll = rows.len().saturating_sub(visible);
  let scroll = app.help_scroll.min(max_scroll);
  let hint = if max_scroll > 0 {
    " j/k, <C-d>/<C-u>, g/G scroll; any other key closes"
  } else {
    " press any key to close"
  };
  let width = (key_w + desc_w + 6).max(display_width(hint) + 3);
  let popup = popup_area(area, width, rows.len());

  let key_style = Style::new().fg(theme.help_key.0);
  let desc_style = Style::new().fg(theme.fg.0);
  let mut lines: Vec<Line> = rows
    .iter()
    .skip(scroll)
    .take(visible)
    .map(|(keys, desc)| {
      let pad = key_w - display_width(keys) + 2;
      Line::from(vec![
        Span::styled(format!(" {keys}{}", " ".repeat(pad)), key_style),
        Span::styled(desc.as_str(), desc_style),
      ])
    })
    .collect();
  lines.push(Line::default());
  lines.push(Line::styled(hint, Style::new().fg(theme.dim.0)));

  let mut block = Block::bordered()
    .title(" Help ".bold())
    .border_style(Style::new().fg(theme.border.0));
  if max_scroll > 0 && visible > 0 {
    let position = format!(" {}-{}/{} ", scroll + 1, scroll + visible, rows.len());
    block = block.title_top(Line::styled(position, Style::new().fg(theme.dim.0)).right_aligned());
  }

  Clear.render(popup, buf);
  Paragraph::new(lines).block(block).render(popup, buf);
}

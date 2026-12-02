//! The device list: volumes grouped by kind, drawn in the parent column at a volume's root
//! and in the current column once entered with `h`.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use super::columns::cursor_style;
use super::text::{display_width, truncate};
use crate::app::{App, DeviceRow, device_row_of};
use crate::config::Theme;
use crate::fs::meta::human_size_compact;
use crate::fs::mounts::{Volume, VolumeKind};
use crate::nav::passive_offset;

/// Draws the device list in `area` with the `selected`-th volume highlighted, scrolled the
/// way passive lists are (see [`passive_offset`]), as the mouse handling expects.
pub fn draw(buf: &mut Buffer, area: Rect, app: &App, selected: Option<usize>) {
  let rows = app.device_rows();
  let height = area.height as usize;
  let selected_row = selected.map(|i| device_row_of(&rows, i));
  let offset = passive_offset(selected_row.unwrap_or(0), rows.len(), height);
  for (y, (i, row)) in rows
    .iter()
    .enumerate()
    .skip(offset)
    .take(height)
    .enumerate()
  {
    let rect = Rect::new(area.x, area.y + y as u16, area.width, 1);
    match row {
      DeviceRow::Group(name) => draw_group(buf, rect, name, &app.config.theme),
      DeviceRow::Volume(volume) => draw_volume(buf, rect, volume, selected_row == Some(i), app),
    }
  }
}

fn draw_group(buf: &mut Buffer, row: Rect, name: &str, theme: &Theme) {
  let gutter = u16::from(row.width > 3);
  let width = row.width.saturating_sub(gutter) as usize;
  let style = Style::new().fg(theme.dim.0);
  buf.set_stringn(row.x + gutter, row.y, truncate(name, width), width, style);
}

/// `icon name  tag`, then the free space and the eject marker flush with the right edge.
/// When room runs out the tag goes first, then the size, as entry rows drop their info.
fn draw_volume(buf: &mut Buffer, row: Rect, volume: &Volume, highlighted: bool, app: &App) {
  let theme = &app.config.theme;
  let width = row.width as usize;
  if width == 0 {
    return;
  }
  let fg = if volume.mounted || volume.mount_point.is_some() {
    theme.fg.0
  } else {
    theme.dim.0
  };
  let base = Style::new().fg(fg);
  let cursor = highlighted.then(|| cursor_style(base, theme));
  if let Some(style) = cursor {
    buf.set_style(row, style);
  }
  let pick = |own: Style| cursor.unwrap_or(own);

  let mut space = width;
  let gutter = usize::from(space > 3);
  space -= gutter;
  // The eject marker's column is kept for every row, so sizes line up.
  let eject_w = usize::from(space > 6);
  space -= eject_w;
  let size = size_text(volume, app);
  let size = size.filter(|s| space > display_width(s) + 1 + 4);
  let size_w = size.as_ref().map_or(0, |s| display_width(s) + 1);
  space -= size_w;

  let icon = icon(volume.kind, app.config.icons);
  let icon_style = pick(
    Style::new().fg(if volume.mounted || volume.mount_point.is_some() {
      kind_color(volume.kind, theme)
    } else {
      theme.dim.0
    }),
  );
  let mut x = row.x + gutter as u16;
  let icon_w = display_width(icon) + 1;
  if space > icon_w {
    buf.set_stringn(x, row.y, icon, space, icon_style);
    x += icon_w as u16;
    space -= icon_w;
  }
  let name = crate::fs::entry::sanitize(&volume.name);
  let tag = tag(volume);
  let name_w = display_width(&name);
  if !tag.is_empty() && space >= name_w + 2 + display_width(&tag) {
    buf.set_stringn(x, row.y, &name, space, pick(base));
    let tag_x = x + (name_w + 2) as u16;
    buf.set_stringn(
      tag_x,
      row.y,
      &tag,
      space - name_w - 2,
      pick(Style::new().fg(theme.dim.0)),
    );
  } else {
    buf.set_stringn(x, row.y, truncate(&name, space), space, pick(base));
  }

  let right = row.x + (width - eject_w - size_w) as u16;
  if let Some(size) = size {
    let style = pick(Style::new().fg(if volume.mounted {
      theme.fg.0
    } else {
      theme.dim.0
    }));
    buf.set_stringn(right + 1, row.y, &size, size_w, style);
  }
  if eject_w > 0 && volume.can_eject() {
    let style = pick(Style::new().fg(theme.device_eject.0));
    buf.set_stringn(row.right() - 1, row.y, "⏏", 1, style);
  }
}

/// The free space of a mounted volume, `unmounted` for one that is not. Automount points
/// not yet mounted show nothing: they mount when entered.
fn size_text(volume: &Volume, app: &App) -> Option<String> {
  if !volume.mounted {
    return volume
      .mount_point
      .is_none()
      .then(|| "unmounted".to_string());
  }
  let (free, _) = app.volume_space(volume.mount_point.as_deref()?)?;
  Some(human_size_compact(free, app.config.binary_size_prefix))
}

/// The filesystem type, without the `fuse.` of FUSE filesystems.
pub fn tag(volume: &Volume) -> String {
  volume
    .fs_type
    .strip_prefix("fuse.")
    .unwrap_or(&volume.fs_type)
    .to_string()
}

/// A Nerd Font glyph for the kind of volume, or an ASCII marker.
pub fn icon(kind: VolumeKind, nerd: bool) -> &'static str {
  match (kind, nerd) {
    (VolumeKind::Disk, true) => "\u{f0a0}",
    (VolumeKind::Removable, true) => "\u{f287}",
    (VolumeKind::Optical, true) => "\u{f192}",
    (VolumeKind::Phone, true) => "\u{f10b}",
    (VolumeKind::Network, true) => "\u{f233}",
    (VolumeKind::Disk, false) => "=",
    (VolumeKind::Removable, false) => "~",
    (VolumeKind::Optical, false) => "o",
    (VolumeKind::Phone, false) => "%",
    (VolumeKind::Network, false) => "@",
  }
}

pub fn kind_color(kind: VolumeKind, theme: &Theme) -> Color {
  match kind {
    VolumeKind::Disk => theme.device_disk.0,
    VolumeKind::Removable | VolumeKind::Optical => theme.device_removable.0,
    VolumeKind::Phone => theme.device_phone.0,
    VolumeKind::Network => theme.device_network.0,
  }
}

/// What the preview column shows for a volume that is not mounted.
pub fn details(volume: &Volume, binary: bool) -> Vec<(String, String)> {
  let mut rows = vec![("Device".to_string(), volume.source.clone())];
  if !volume.fs_type.is_empty() {
    rows.push(("Type".to_string(), tag(volume)));
  }
  if let Some(size) = volume.size {
    rows.push(("Size".to_string(), human_size_compact(size, binary)));
  }
  let state = match &volume.mount_point {
    Some(_) => "mounted when entered",
    None => "not mounted; l mounts it",
  };
  rows.push(("State".to_string(), state.to_string()));
  rows
}

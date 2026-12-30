//! Custom chrome. The native bar itself is the preview; no second window or web view.
use super::*;

pub(super) const HEX_EDIT: u8 = 249;
pub(super) const TINT: u8 = 19;
pub(super) const FADE: u8 = 20;
pub(super) const RADIUS: u8 = 21;
pub(super) const WIDTH: u8 = 22;
pub(super) const HEIGHT: u8 = 23;
pub(super) const SLOT: u8 = 24;
pub(super) const RESET: u8 = 25;
const SWATCHES: [u32; 7] = [0x191a22, 0x3e4251, 0x6446ae, 0x236296, 0x14766a, 0xffb7cd, 0xffdfbf];

pub(super) fn parse_hex(input: &str) -> Option<u32> {
    let s = input.trim();
    let s = s.strip_prefix('#').unwrap_or(s);
    if !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match s.len() {
        6 => u32::from_str_radix(s, 16).ok(),
        3 => Some(s.bytes().fold(0, |v, b| v * 256 + (b as char).to_digit(16).unwrap() * 17)),
        _ => None,
    }
}

fn foreground(rgb: u32) -> u32 {
    let y = (rgb >> 16 & 255) * 299 + (rgb >> 8 & 255) * 587 + (rgb & 255) * 114;
    if y >= 135_000 {
        0x15141c
    } else {
        0xffffff
    }
}

impl BarStyle {
    /// A swatch or confirmed HEX value must be visible, even if the previous
    /// tint was fully transparent. Keep all intermediate blends unchanged.
    pub(super) fn select_tint(&mut self, color: Option<u32>) {
        self.color = color;
        if self.transparency >= 4 {
            self.transparency = 0;
        }
    }

    pub(super) fn tab_limit(self) -> i32 {
        [152, 224, 284, 344][self.width.min(3) as usize]
    }

    pub(super) fn radius(self, normal: i32) -> i32 {
        [0, 6, normal, 17][self.corners.min(3) as usize]
    }

    fn wall_palette(self, k: Colors, backdrop: u32, private: bool) -> (Colors, u32) {
        let tint = self.color.unwrap_or(k.bar) & 0xffffff;
        let tint = if private { lerp(tint, 0x4a2a86, 0.45) } else { tint };
        let alpha = [255u32, 191, 128, 64, 0][self.transparency.min(4) as usize];
        let bar = lerp(backdrop, tint, alpha as f32 / 255.0);
        (Self::ink(k, bar), (alpha << 24) | tint)
    }

    // The vertical tab rail keeps its own theme gradient.
    fn palette(self, k: Colors, grad: (u32, u32), private: bool) -> (Colors, u32, u32) {
        let tint = self.color.unwrap_or(k.bar) & 0xffffff;
        let layer = |accent| {
            let backdrop = lerp(k.bar, accent, 0.38);
            let color = lerp(tint, backdrop, self.transparency.min(4) as f32 * 0.25);
            if private {
                lerp(color, 0x4a2a86, 0.45)
            } else {
                color
            }
        };
        let (a, b) = (layer(grad.0), layer(grad.1));
        if self.color.is_none() && self.transparency == 0 {
            return (k, a, b);
        }
        (Self::ink(k, lerp(a, b, 0.5)), a, b)
    }

    fn ink(k: Colors, bar: u32) -> Colors {
        let text = foreground(bar);
        let dim = lerp(bar, text, 0.87);
        let hover = lerp(bar, if text == 0xffffff { 0 } else { 0xffffff }, 0.29);
        Colors { bar, text, dim, hover, ..k }
    }
}

fn movable(h: Hit) -> Option<usize> {
    match h {
        Hit::Forward => Some(FORWARD),
        Hit::Reload => Some(RELOAD),
        Hit::Home => Some(HOME),
        Hit::Tool(id) => Some(id as usize),
        _ => None,
    }
}

impl App {
    /// Retain just the top strip after leaving Home. Its pixels come from the
    /// same full-window cover crop as Home, never from the current website.
    fn copy_bar_wall(&mut self, buf: &Surface, h: i32, window_h: i32) -> Option<u32> {
        if self.set.bar_style.transparency == 0 || self.plain_wall() {
            self.bar_wall = None;
            return None;
        }
        let key = self.wall_key();
        let w = buf.w;
        let matches = self.bar_wall.as_ref().is_some_and(|(name, height, strip, _)| {
            *name == key && *height == window_h && strip.w == w && strip.h == h
        });
        if !matches {
            // Restoring a website needs only the toolbar. Reuse Home's bitmap if
            // available, otherwise draw the identical crop directly into the strip.
            let cached = self.wall.as_ref().is_some_and(|(name, sf)| *name == key && sf.w == w && sf.h == window_h);
            let direct = if cached { None } else { self.file_wall(&key, buf.dc, w, window_h, h) };
            let (name, strip) = if let Some(strip) = direct {
                (key, strip)
            } else {
                self.prepare_wall(buf.dc, w, window_h);
                let (name, sf) = self.wall.as_ref()?;
                let strip = Surface::new(buf.dc, w, h);
                if sf.w == w && sf.h == window_h {
                    sf.copy_to(strip.dc, 0, 0);
                } else {
                    sf.stretch_to(strip.dc, 0, 0, w, window_h);
                }
                (name.clone(), strip)
            };
            // Sample only when the strip changes, not on hover or every paint.
            let mut rgb = [0u32; 3];
            for i in 0..12 {
                let px = unsafe { GetPixel(strip.dc, w * (2 * i + 1) / 24, h / 4) }.0;
                rgb[0] += px & 255;
                rgb[1] += (px >> 8) & 255;
                rgb[2] += (px >> 16) & 255;
            }
            let average = ((rgb[0] / 12) << 16) | ((rgb[1] / 12) << 8) | (rgb[2] / 12);
            self.bar_wall = Some((name, window_h, strip, average));
        }
        let (_, _, strip, average) = self.bar_wall.as_ref()?;
        strip.copy_to(buf.dc, 0, 0);
        Some(*average)
    }

    pub(super) fn paint_top_background(&mut self, buf: &Surface, h: i32, window_h: i32) -> u32 {
        let style = self.set.bar_style;
        let k = self.col();
        let r = rect(0, 0, buf.w, h);
        let backdrop = self.copy_bar_wall(buf, h, window_h);
        let c = Canvas::new(buf);
        if style.transparency == 0 {
            return self.paint_bar_background(&c, r);
        }
        if backdrop.is_none() {
            c.fill(&r, k.page);
        }
        let (ink, overlay) = style.wall_palette(k, backdrop.unwrap_or(k.page), self.private);
        if overlay >> 24 != 0 {
            c.shade(&r, overlay);
        }
        self.bar_ink = Some(ink);
        ink.bar
    }

    pub(super) fn paint_bar_background(&mut self, c: &Canvas, r: RECT) -> u32 {
        let (ink, a, b) = self.set.bar_style.palette(self.col(), self.grad(), self.private);
        if a == b {
            c.fill(&r, a);
        } else {
            c.round2(&inset(&r, -2), 1, op(a), op(b));
        }
        self.bar_ink = Some(ink);
        ink.bar
    }

    pub(super) fn draw_tool(&mut self, c: &Canvas, i: usize, r: RECT, fwd: bool, stop: bool) {
        let (glyph, hit) = match i {
            FORWARD => (TOOLS[i].0, Hit::Forward),
            RELOAD => (if stop { "\u{E711}" } else { TOOLS[i].0 }, Hit::Reload),
            HOME => (TOOLS[i].0, Hit::Home),
            _ => (if i == LINK && self.copied { "\u{E73E}" } else { TOOLS[i].0 }, Hit::Tool(i as u8)),
        };
        self.button(c, r, glyph, hit, i != FORWARD || fwd, None);
    }

    // Exchange slots on release. No settings writes during mouse movement.
    pub(in crate::app) fn swap_bar_buttons(&mut self, from: Option<Hit>, to: Option<Hit>) -> bool {
        let (Some(a), Some(b)) = (from, to) else { return false };
        if a == b {
            return false;
        }
        if !matches!(a, Hit::Set(SLOT, _)) && movable(a).is_none() {
            return false;
        }
        let order = &mut self.set.bar_style.order;
        let slot = |hit| match hit {
            Hit::Set(SLOT, index) if (index as usize) < order.len() => Some(index as usize),
            _ => order.iter().position(|&id| Some(id as usize) == movable(hit)),
        };
        if let (Some(x), Some(y)) = (slot(a), slot(b)) {
            order.swap(x, y);
            self.save_settings();
            return true;
        }
        false
    }

    pub(super) fn change_bar(&mut self, key: u8, v: u8) {
        let style = &mut self.set.bar_style;
        match key {
            TINT if v == 0 => style.select_tint(None),
            TINT => {
                if let Some(rgb) = SWATCHES.get(v as usize - 1) {
                    style.select_tint(Some(*rgb));
                } else {
                    let hex = format!("#{:06X}", style.color.unwrap_or(self.col().bar));
                    self.open_name(HEX_EDIT, &hex);
                    return;
                }
            }
            FADE => style.transparency = v.min(4),
            RADIUS => style.corners = v.min(3),
            WIDTH => style.width = v.min(3),
            HEIGHT => style.height = v.min(3),
            SLOT => {
                if let Some(&id) = style.order.get(v as usize) {
                    self.set.tools ^= 1 << id;
                }
            }
            RESET => {
                *style = BarStyle::default();
                self.set.tools = store::TOOLS_DEFAULT;
            }
            _ => return,
        }
        self.save_settings();
    }

    pub(super) fn bar_options(&mut self, c: &Canvas, f: &mut Flow) {
        let style = self.set.bar_style;
        let k = self.col();
        let dpi = self.dpi;
        let s = |v: i32| v * dpi / 96;
        self.group(f, "Bilah peramban");
        if self.want(f, &["Warna bilah", "HEX", "Tema"]) {
            let wide = f.w >= s(538);
            let r = self.next(c, f, s(if wide { 64 } else { 100 }));
            let cy = r.bottom - s(if wide { 32 } else { 26 });
            let step = s(35).min((f.w - s(92)) / 8);
            let right = r.right - s(18);
            let x = right - s(88) - step * 8;
            let hex = style.color.map(|rgb| format!("#{:06X}", rgb & 0xffffff));
            self.row_card(
                c,
                RECT { bottom: r.top + s(60), ..r },
                "Warna bilah",
                hex.as_deref().unwrap_or("Tema"),
                if wide { x } else { right },
                0.0,
            );
            for i in 0..=SWATCHES.len() {
                let selected = if i == 0 { style.color.is_none() } else { style.color == Some(SWATCHES[i - 1]) };
                let hit = Hit::Set(TINT, i as u8);
                let cx = x + i as i32 * step + step / 2;
                let d = (step - s(7)).min(s(26));
                let chip = rect(cx - d / 2, cy - d / 2, d, d);
                if selected || self.hover == Some(hit) {
                    c.round(&inset(&chip, -s(3)), s(16), op(k.text));
                }
                c.round(&inset(&chip, -s(1)), s(15), op(k.page));
                if i == 0 {
                    let (a, b) = self.grad();
                    c.round2(&chip, d / 2, a, b);
                    c.text("\u{E790}", &chip, &self.fonts.icon, 0xffffff, CENTER);
                } else {
                    c.round(&chip, d / 2, op(SWATCHES[i - 1]));
                }
                self.hits.push((rect(cx - step / 2, cy - s(18), step, s(36)), hit));
            }
            self.pill(c, rect(right - s(82), cy - s(17), s(82), s(34)), "", "HEX", Hit::Set(TINT, 255), false);
        }
        self.set_pick(
            c,
            f,
            "Transparansi bilah",
            if style.transparency >= 4 {
                "Warna disembunyikan. Pilih warna untuk menampilkannya."
            } else {
                "Wallpaper di balik bilah"
            },
            &["0%", "25%", "50%", "75%", "100%"],
            style.transparency.min(4) as usize,
            FADE,
        );
        self.set_pick(
            c,
            f,
            "Sudut bilah",
            "Tab dan kotak alamat",
            &["0", "6", "Otomatis", "17"],
            style.corners.min(3) as usize,
            RADIUS,
        );
        self.set_pick(
            c,
            f,
            "Lebar maksimum tab",
            "Tab mendatar",
            &["152", "224", "284", "344"],
            style.width.min(3) as usize,
            WIDTH,
        );
        self.set_pick(c, f, "Tinggi tab", "Tab mendatar", &["−4", "0", "+5", "+10"], style.height.min(3) as usize, HEIGHT);
        if self.want(f, &["Posisi tombol", "Seret untuk menukar, klik untuk tampil atau sembunyi"]) {
            let r = self.next(c, f, s(112));
            self.row_card(
                c,
                RECT { bottom: r.top + s(56), ..r },
                "Posisi tombol",
                "Seret untuk menukar, klik untuk tampil atau sembunyi",
                r.right - s(4),
                0.0,
            );
            let n = style.order.len() as i32;
            let step = s(50).min((f.w - s(30)) / n);
            let x = (r.left + r.right - step * n - s(24)) / 2;
            let cy = r.bottom - s(30);
            c.fill(&rect(x + 3 * step + s(12), cy - s(14), 1, s(28)), k.dim);
            for (i, &id) in style.order.iter().enumerate() {
                let hit = Hit::Set(SLOT, i as u8);
                let area = rect(x + i as i32 * step + if i < 3 { 0 } else { s(24) }, cy - s(20), step - s(4), s(40));
                let on = self.tool(id as usize);
                let hot = self.pressed == Some(hit) || self.hover == Some(hit);
                let bg = if hot {
                    self.deep()
                } else if on {
                    k.field
                } else {
                    k.page
                };
                let fg = if hot {
                    0xffffff
                } else if on {
                    k.text
                } else {
                    lerp(k.dim, k.page, 0.55)
                };
                c.round(&area, s(10), op(bg));
                c.text(TOOLS[id as usize].0, &area, &self.fonts.icon, fg, CENTER);
                if on {
                    c.round(&rect((area.left + area.right) / 2 - s(7), area.bottom - s(5), s(14), s(2)), s(1), op(self.ac()));
                }
                self.hits.push((area, hit));
            }
        }
        self.set_button(c, f, "Tombol toolbar", "Pilih tombol yang tampil, atau klik kanan di toolbar", "Atur", 11, false);
        if self.want(f, &["Kembalikan bawaan", "Bilah peramban"]) {
            let r = self.next(c, f, s(60));
            let label = "Kembalikan bawaan";
            let bw = c.text_width(tr(label), &self.fonts.semi) + s(36);
            let right = r.right - s(18);
            self.row_card(c, r, "Bilah peramban", "Warna, ukuran dan posisi tombol", right - bw, 0.0);
            self.pill(c, rect(right - bw, r.top + s(12), bw, s(36)), "", label, Hit::Set(RESET, 0), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_profile_keeps_sizes_and_tools() {
        let s: Settings = serde_json::from_str(r#"{"compact":true,"tools":3}"#).unwrap();
        assert!(s.compact);
        assert_eq!(s.tools, 3);
        let bar = s.bar_style;
        assert_eq!((bar.tab_limit(), bar.height_delta(), bar.radius(11), bar.radius(17)), (224, 0, 11, 17));
        assert_eq!(bar.order, [FORWARD, RELOAD, HOME, OFFICE, LINK, HISTORY, MARKS, LOADS].map(|i| i as u8));
        let c = colors(0, false, false);
        let (k, a, b) = bar.palette(c, (0, 0), false);
        assert_eq!((k.text, a, b), (c.text, c.bar, c.bar));
    }

    #[test]
    fn picking_color_reveals_hidden_tint_but_keeps_partial_transparency() {
        let k = colors(10, false, false);
        let (_, a, b, _) = THEMES[10];
        let mut style = BarStyle { color: Some(0x14766a), transparency: 4, ..BarStyle::default() };
        for color in [Some(SWATCHES[4]), parse_hex("#0F8"), None] {
            style.transparency = 4;
            style.select_tint(color);
            let (_, left, right) = style.palette(k, (a, b), false);
            let expected = color.unwrap_or(k.bar);
            assert_eq!((style.transparency, left, right), (0, expected, expected));
        }
        let mut previous = None;
        for step in 0..=4 {
            style.transparency = step;
            if step < 4 {
                style.select_tint(Some(0x14766a));
            }
            assert_eq!(style.transparency, step);
            let (_, left, right) = style.palette(k, (a, b), false);
            assert_ne!(previous, Some((left, right)));
            previous = Some((left, right));
        }
        assert_eq!(style.color, Some(0x14766a));
    }

    #[test]
    fn toolbar_blends_with_the_wallpaper_and_preserves_the_edit_field() {
        let k = colors(1, false, false);
        for (step, alpha) in [255, 191, 128, 64, 0].into_iter().enumerate() {
            let style = BarStyle { color: Some(0xffb7cd), transparency: step as u8, ..Default::default() };
            let (ink, overlay) = style.wall_palette(k, 0x010237, false);
            assert_eq!(overlay >> 24, alpha);
            assert_eq!(ink.bar, lerp(0x010237, 0xffb7cd, alpha as f32 / 255.0));
            assert_eq!(ink.field, k.field);
        }
        let clear = BarStyle { transparency: 4, ..Default::default() };
        assert_eq!(clear.wall_palette(k, 0x101010, false).0.text, 0xffffff);
        assert_eq!(clear.wall_palette(k, 0xfefefe, false).0.text, 0x15141c);
    }

    #[test]
    fn validate_hex_and_contrast() {
        assert_eq!(parse_hex(" #f9C "), Some(0xff99cc));
        assert_eq!(parse_hex("0F0e0D"), Some(0x0f0e0d));
        for s in ["", "##122", "fff0", "+12345", "💖", "00jj00"] {
            assert_eq!(parse_hex(s), None);
        }
        let k = colors(1, false, false);
        for (rgb, text) in [(0x000000, 0xffffff), (0xffffff, 0x15141c)] {
            let bar = BarStyle { color: Some(rgb), ..BarStyle::default() };
            let (ink, a, b) = bar.palette(k, (0xff0000, 0xffee88), false);
            assert_eq!((a, b, ink.text, ink.field), (rgb, rgb, text, k.field));
            let glass = BarStyle { transparency: 4, ..bar };
            let (_, left, right) = glass.palette(k, (0xff0000, 0xffee88), false);
            assert_ne!(left, right);
        }
    }

    #[test]
    fn custom_order_round_trips_and_bad_indices_are_safe() {
        let mut bar =
            BarStyle { color: Some(0xffb7cd), corners: 0, width: 0, height: 3, transparency: 2, ..BarStyle::default() };
        bar.order.swap(0, 7);
        let value = serde_json::to_string(&bar).unwrap();
        assert_eq!(serde_json::from_str::<BarStyle>(&value).unwrap(), bar);
        // Legacy 7-slot order migrates cleanly by inserting Office Mode (12) right after the address bar.
        let legacy: BarStyle = serde_json::from_str(r#"{"order":[2,1,0,9,8,7,10]}"#).unwrap();
        assert_eq!(legacy.order, [2, 1, 0, 12, 9, 8, 7, 10]);
        let invalid: BarStyle =
            serde_json::from_str(r#"{"order":[0,1,1,255,7,8,9],"height":250,"width":220,"corners":250}"#).unwrap();
        assert_eq!(invalid.order, TOOL_ORDER);
        assert_eq!((invalid.height_delta(), invalid.radius(17), invalid.tab_limit()), (10, 17, 344));
    }
}

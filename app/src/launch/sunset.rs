//! Half-block sunset splash and a compact, transparent wave footer.
use std::io::{self, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    execute, queue,
    style::{Color, Print, ResetColor, SetBackgroundColor, SetForegroundColor},
    terminal::{EnterAlternateScreen, LeaveAlternateScreen},
};

use super::ui::{LOGO_ROWS, Layout};

type Rgb = [u8; 3];
const NIGHT: Rgb = [15, 11, 40];
const VIOLET: Rgb = [71, 27, 105];
const PINK: Rgb = [255, 75, 156];
const GOLD: Rgb = [255, 218, 112];
const CYAN: Rgb = [104, 239, 255];

fn color([r, g, b]: Rgb) -> Color {
    Color::Rgb { r, g, b }
}

fn blend(a: Rgb, b: Rgb, t: f32) -> Rgb {
    std::array::from_fn(|i| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t.clamp(0., 1.)) as u8)
}

struct Landscape {
    horizon: i32,
    height: i32,
    radius: i32,
    center: i32,
}

impl Landscape {
    fn new(layout: Layout) -> Self {
        let width = i32::from(layout.cols);
        let height = i32::from(layout.rows) * 2;
        Self {
            horizon: height * 7 / 10,
            height,
            radius: (width / 5).min((height / 6).max(2)),
            center: width / 2,
        }
    }

    fn pixel(&self, x: i32, y: i32) -> Rgb {
        let up = self.horizon - y;
        if up <= 0 {
            // Rays diverge from the vanishing point. Cross streets spread out toward the viewer.
            let depth = -up as f32 / (self.height - self.horizon) as f32;
            let spacing = 3. + depth * 20.;
            let ray = (x - self.center) as f32 / spacing;
            let grid_height = self.height - self.horizon;
            if [0, 8, 23, 49, 93]
                .iter()
                .any(|percent| -up == grid_height * percent / 100)
            {
                return blend(PINK, VIOLET, depth * 0.8);
            }
            if (ray - ray.round()).abs() * spacing < 0.55 {
                return [109, 57, 178];
            }
            return blend([39, 13, 69], NIGHT, depth);
        }

        // Two ridges of different scales, outlined by the sunset.
        for (period, offset, scale, fill, rim) in [
            (23, 3, 10, NIGHT, [105, 69, 169]),
            (37, 17, 6, [70, 24, 91], [243, 98, 171]),
        ] {
            let peak = |p: i32| (2 * ((x + offset) % p) - p).abs() as f32 / p as f32;
            let ridge = (self.horizon as f32 * (0.25 + peak(period) + 0.25 * peak(9)) / scale as f32) as i32;
            if up <= ridge {
                return if up == ridge { rim } else { fill };
            }
        }

        let r = self.radius;
        let dx = x - self.center;
        let dy = r + self.horizon / 7 - up;
        if dx.abs() <= r && dy.abs() <= r && dx * dx + dy * dy <= r * r && (dy < 0 || dy % 3 != 1) {
            return blend(GOLD, PINK, (dy + r) as f32 / (2 * r) as f32);
        }
        let t = y as f32 / self.horizon as f32;
        let seed = (x as u32).wrapping_mul(2654435761) ^ (y as u32).wrapping_mul(2246822519);
        if t < 0.55 && seed.is_multiple_of(137) {
            return if seed & 1 == 0 { CYAN } else { [195, 153, 249] };
        }
        if t < 0.55 {
            blend(NIGHT, VIOLET, t * 1.8)
        } else {
            blend(VIOLET, [244, 83, 128], (t - 0.55) / 0.45)
        }
    }

    fn draw(&self, out: &mut impl Write, layout: Layout, top: u16) -> io::Result<()> {
        let width = layout.cols - 1; // Never trigger auto-wrap at the bottom right.
        for row in 0..layout.rows {
            queue!(out, MoveTo(0, top + row))?;
            let mut last = None;
            for col in 0..width {
                let x = i32::from(col);
                let y = i32::from(row) * 2;
                let pair = (self.pixel(x, y), self.pixel(x, y + 1));
                if last != Some(pair) {
                    queue!(
                        out,
                        SetForegroundColor(color(pair.0)),
                        SetBackgroundColor(color(pair.1))
                    )?;
                    last = Some(pair);
                }
                queue!(out, Print('▀'))?;
            }
        }
        queue!(out, ResetColor)
    }
}

// The splash needs this preference before the database opens.
#[derive(Clone, Copy)]
pub(super) enum Artwork {
    Wallpaper,
    Splash,
}

impl Artwork {
    fn file(self) -> &'static str {
        match self {
            Self::Wallpaper => "wallpaper.json",
            Self::Splash => "splash.json",
        }
    }

    pub(super) fn configured(self) -> bool {
        std::fs::read(crate::config_folder().join(self.file()))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| match self {
                Self::Wallpaper => false,
                // Respect the original combined switch for existing users.
                Self::Splash => {
                    !crate::config_folder().join(Self::Wallpaper.file()).exists() || Self::Wallpaper.configured()
                }
            })
    }

    pub(super) fn toggle(self) -> Result<(), String> {
        if matches!(self, Self::Wallpaper) && !crate::config_folder().join(Self::Splash.file()).exists() {
            crate::save_setting(Self::Splash.file(), &Self::Splash.configured())?;
        }
        crate::save_setting(self.file(), &!self.configured())
    }

    pub(super) fn enabled(self) -> bool {
        color_enabled() && self.configured()
    }
}

pub(super) fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

pub(super) const WAVE_ROWS: usize = 5;

/// Braille cells give us a 2×4 dot grid without painting over the terminal background.
pub(super) fn wallpaper(out: &mut impl Write, layout: Layout, panel_rows: usize) -> io::Result<()> {
    if layout.cols < 80 || panel_rows + WAVE_ROWS > usize::from(layout.rows) {
        return Ok(());
    }

    const DOTS: [[u8; 4]; 2] = [[1, 2, 4, 64], [8, 16, 32, 128]];
    let mut cells = vec![[0u8; WAVE_ROWS]; layout.width];
    let cycles = (layout.width as f32 / 78.).clamp(1.5, 5.);
    for (col, cell) in cells.iter_mut().enumerate() {
        for (half, dots) in DOTS.iter().enumerate() {
            let phase = (2 * col + half) as f32 / (2 * layout.width) as f32 * cycles * std::f32::consts::TAU;
            for strand in 0..6 {
                let t = strand as f32 / 5.;
                let wave = (phase + t * 1.8).sin() * 4.5 + (phase * 0.53 - t).cos() * 1.5;
                let y = (8.5 + wave + t * 4.).round() as usize;
                cell[y / 4] |= dots[y % 4];
            }
        }
    }

    let violet = [167, 95, 255];
    for row in 0..WAVE_ROWS {
        queue!(
            out,
            MoveTo(layout.indent as u16, layout.rows - WAVE_ROWS as u16 + row as u16)
        )?;
        for (col, cell) in cells.iter().enumerate() {
            let t = col as f32 / layout.width as f32;
            let hue = if t < 0.5 {
                blend(PINK, violet, t * 2.)
            } else {
                blend(violet, CYAN, t * 2. - 1.)
            };
            if cell[row] == 0 {
                queue!(out, Print(' '))?;
            } else {
                let glyph = char::from_u32(0x2800 + u32::from(cell[row])).unwrap();
                queue!(out, SetForegroundColor(color(hue)), Print(glyph))?;
            }
        }
    }
    queue!(out, ResetColor)
}

fn splash(out: &mut impl Write, layout: Layout) -> io::Result<()> {
    Landscape::new(layout).draw(out, layout, 0)?;
    let x = (layout.cols - 44) / 2;
    let top = layout.rows / 8;
    for (i, (job, finder, _)) in LOGO_ROWS.iter().enumerate() {
        queue!(
            out,
            MoveTo(x, top + i as u16),
            SetBackgroundColor(color(NIGHT)),
            SetForegroundColor(color(GOLD)),
            Print(job),
            SetForegroundColor(color(PINK)),
            Print(finder)
        )?;
    }
    queue!(
        out,
        MoveTo((layout.cols - 24) / 2, layout.rows - 3),
        SetForegroundColor(color(CYAN)),
        Print("   Loading JobFinder…   "),
        ResetColor
    )
}

/// A fast startup never switches screens. Dropping the sender also wakes the
/// painter on an early error, before any prompt or diagnostic can be printed.
pub(crate) fn while_loading<T>(load: impl FnOnce() -> T) -> T {
    let layout = Layout::measure();
    if !Artwork::Splash.enabled() || layout.cols < 48 || layout.rows < 18 {
        return load();
    }
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        scope.spawn(move || {
            if wait.recv_timeout(Duration::from_millis(180)) == Err(RecvTimeoutError::Timeout) {
                let mut frame = Vec::new();
                if splash(&mut frame, layout).is_ok() && wait.try_recv() == Err(mpsc::TryRecvError::Empty) {
                    let mut out = io::stdout();
                    let _ = execute!(out, EnterAlternateScreen, Hide);
                    let _ = out.write_all(&frame).and_then(|_| out.flush());
                    let _ = wait.recv();
                    let _ = execute!(out, ResetColor, Show, LeaveAlternateScreen);
                }
            }
        });
        let result = load();
        drop(done);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_only_uses_spare_rows() {
        let layout = Layout::from_size(120, 32);
        let mut frame = Vec::new();
        wallpaper(&mut frame, layout, 28).unwrap();
        assert!(frame.is_empty());
        wallpaper(&mut frame, layout, 20).unwrap();
        let text = String::from_utf8(frame).unwrap();
        assert!(text.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)));
        assert!(!text.contains('▀'));
        assert_eq!(text.matches('H').count(), WAVE_ROWS);
    }

    #[test]
    fn splash_reserves_space_for_the_wordmark_and_status() {
        for (cols, rows) in [(48, 18), (80, 24), (160, 50)] {
            let layout = Layout::from_size(cols, rows);
            let mut frame = Vec::new();
            splash(&mut frame, layout).unwrap();
            let text = String::from_utf8(frame).unwrap();
            assert!(text.contains(LOGO_ROWS[0].0));
            assert!(text.contains("Loading JobFinder"));
            assert!(!text.contains('\n'));
        }
    }

    #[test]
    fn sun_has_a_gold_crown_and_a_gap_below_its_equator() {
        let scene = Landscape::new(Layout::from_size(120, 32));
        let middle = scene.horizon - scene.horizon / 7 - scene.radius;
        assert_eq!(scene.pixel(scene.center, middle - scene.radius), GOLD);
        assert_eq!(
            scene.pixel(scene.center, middle + 1),
            scene.pixel(scene.center + scene.radius + 1, middle + 1)
        );
    }
}

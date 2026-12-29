use crate::supervisor::{BridgeState, BridgeStatus};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tauri::{image::Image, menu::MenuItem, AppHandle, Runtime, Wry};

pub const TRAY_ID: &str = "main";
const PULSE_INTERVAL: Duration = Duration::from_millis(200);
const PULSE_LEVELS: [u8; 8] = [64, 96, 144, 208, 255, 208, 144, 96];
const COLORS: [[u8; 3]; 4] = [
    [14, 159, 110],  // connected
    [228, 155, 50],  // starting / reconnecting
    [211, 75, 75],   // action required
    [129, 144, 135], // inactive
];
const BASE_ICON: Image<'static> = tauri::include_image!("icons/tray-64.png");
// macOS template icons are tinted by the system, so only alpha matters. The
// quiet "inactive" state is a dimmed status tile rather than a grey one.
const WHITE: [u8; 3] = [255, 255, 255];
const INACTIVE_TEMPLATE_LEVEL: u8 = 77;
const CONNECTED_TEMPLATE_LEVELS: [u8; 8] = [255; 8];
// Attention is the one non-template macOS icon (a template can't be red), so
// its neutral tiles need a colour readable on both light and dark menu bars.
const ATTENTION_NEUTRAL: [u8; 3] = [128, 128, 128];
const PALETTES: [Palette; 4] = [
    Palette::Connected,
    Palette::Transitional,
    Palette::Attention,
    Palette::Inactive,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Palette {
    Connected = 0,
    Transitional = 1,
    Attention = 2,
    Inactive = 3,
}

/// What the local Mullion agent adds to the tray icon. Ordered by how much
/// it should stand out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentAttention {
    /// Not installed, not added to a server, or a server here: nothing to say.
    #[default]
    Quiet,
    /// Connected to its server.
    Connected,
    /// A Mullion update is available (or running).
    UpdateAvailable,
    /// Added to a server, but not connected (or not running).
    Disconnected,
}

impl AgentAttention {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Connected,
            2 => Self::UpdateAvailable,
            3 => Self::Disconnected,
            _ => Self::Quiet,
        }
    }

    /// The tooltip's agent part.
    fn tooltip_suffix(self) -> &'static str {
        match self {
            Self::Quiet | Self::Connected => "",
            Self::UpdateAvailable => " · Mullion update available",
            Self::Disconnected => " · Mullion disconnected",
        }
    }
}

/// The icon shows the more urgent of the bridge and the agent. The bridge
/// is optional, so an idle bridge next to a connected agent reads as
/// connected.
fn combined_palette(bridge: Palette, agent: AgentAttention) -> Palette {
    match (bridge, agent) {
        (Palette::Attention, _) | (_, AgentAttention::Disconnected) => Palette::Attention,
        (Palette::Transitional, _) | (_, AgentAttention::UpdateAvailable) => Palette::Transitional,
        (Palette::Inactive, AgentAttention::Connected) => Palette::Connected,
        (bridge, _) => bridge,
    }
}

fn palette_from_u8(value: u8) -> Palette {
    PALETTES[usize::from(value).min(PALETTES.len() - 1)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Presentation {
    palette: Palette,
    label: &'static str,
}

impl Presentation {
    fn for_state(state: &BridgeState) -> Self {
        match state {
            BridgeState::Connected => Self {
                palette: Palette::Connected,
                label: "Bridge connected",
            },
            BridgeState::Starting => Self {
                palette: Palette::Transitional,
                label: "Starting bridge",
            },
            BridgeState::Reconnecting => Self {
                palette: Palette::Transitional,
                label: "Reconnecting",
            },
            BridgeState::AgentUnavailable => Self {
                palette: Palette::Attention,
                label: "SSH agent unavailable",
            },
            BridgeState::NeedsPairing => Self {
                palette: Palette::Attention,
                label: "Pairing required",
            },
            BridgeState::Error => Self {
                palette: Palette::Attention,
                label: "Bridge needs attention",
            },
            BridgeState::Unpaired => Self {
                palette: Palette::Inactive,
                label: "Ready to pair",
            },
            BridgeState::Paused => Self {
                palette: Palette::Inactive,
                label: "Bridge paused",
            },
        }
    }
}

struct Inner<R: Runtime> {
    app: AppHandle<R>,
    status_item: MenuItem<R>,
    /// The bridge's own palette and label; the icon combines it with `agent`.
    palette: AtomicU8,
    bridge_label: Mutex<&'static str>,
    agent: AtomicU8,
    shutdown: AtomicBool,
    animation: Mutex<Option<JoinHandle<()>>>,
    blocking_shutdown: Mutex<()>,
    frames: Vec<Vec<Vec<u8>>>,
    template: Vec<bool>,
}

pub struct TrayStatus<R: Runtime = Wry>(Arc<Inner<R>>);

impl<R: Runtime> Clone for TrayStatus<R> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<R: Runtime> TrayStatus<R> {
    pub fn new(app: AppHandle<R>, status_item: MenuItem<R>, status: &BridgeStatus) -> Self {
        let (frames, template): (Vec<_>, Vec<_>) = PALETTES
            .iter()
            .map(|palette| palette_frames(&BASE_ICON, *palette, cfg!(target_os = "macos")))
            .unzip();
        let presentation = Presentation::for_state(&status.state);
        let tray_status = Self(Arc::new(Inner {
            app,
            status_item,
            palette: AtomicU8::new(presentation.palette as u8),
            bridge_label: Mutex::new(presentation.label),
            agent: AtomicU8::new(AgentAttention::Quiet as u8),
            shutdown: AtomicBool::new(false),
            animation: Mutex::new(None),
            blocking_shutdown: Mutex::new(()),
            frames,
            template,
        }));
        tray_status.update(status);
        tray_status
    }

    pub fn launch(&self) {
        let _shutdown = self
            .0
            .blocking_shutdown
            .lock()
            .expect("shutdown mutex poisoned");
        let mut animation = self.0.animation.lock().expect("animation mutex poisoned");
        if self.0.shutdown.load(Ordering::SeqCst) {
            return;
        }
        let tray_status = self.clone();
        *animation = Some(thread::spawn(move || tray_status.animate()));
    }

    pub fn update(&self, status: &BridgeStatus) {
        let presentation = Presentation::for_state(&status.state);
        self.0
            .palette
            .store(presentation.palette as u8, Ordering::SeqCst);
        *self.0.bridge_label.lock().expect("label mutex poisoned") = presentation.label;
        let _ = self.0.status_item.set_text(menu_text(presentation.label));
        self.refresh_tooltip();
    }

    /// The local Mullion agent's part of the icon and tooltip.
    pub fn update_agent(&self, agent: AgentAttention) {
        self.0.agent.store(agent as u8, Ordering::SeqCst);
        self.refresh_tooltip();
    }

    fn refresh_tooltip(&self) {
        let label = *self.0.bridge_label.lock().expect("label mutex poisoned");
        let agent = AgentAttention::from_u8(self.0.agent.load(Ordering::SeqCst));
        if let Some(tray) = self.0.app.tray_by_id(TRAY_ID) {
            let _ = tray.set_tooltip(Some(format!("Mullion — {label}{}", agent.tooltip_suffix())));
        }
    }

    pub fn initial_icon(&self) -> Image<'_> {
        self.icon(self.palette(), 0)
    }

    /// Whether the initial icon is a macOS template image.
    pub fn initial_is_template(&self) -> bool {
        self.0.template[self.palette()]
    }

    pub fn shutdown(&self) {
        self.0.shutdown.store(true, Ordering::SeqCst);
    }

    /// Waits for the last tray update to finish before Tauri tears down its
    /// event loop. Only call this from the updater's background callback.
    #[cfg(windows)]
    pub fn shutdown_for_update(&self) {
        let _shutdown = self
            .0
            .blocking_shutdown
            .lock()
            .expect("shutdown mutex poisoned");
        self.shutdown();
        let animation = self
            .0
            .animation
            .lock()
            .expect("animation mutex poisoned")
            .take();
        if let Some(animation) = animation {
            let _ = animation.join();
        }
    }

    fn animate(&self) {
        let mut frame = 0;
        while !self.0.shutdown.load(Ordering::SeqCst) {
            if let Some(tray) = self.0.app.tray_by_id(TRAY_ID) {
                // Palette is read once so the icon and its template flag
                // can't disagree; set atomically to avoid a flicker on macOS.
                let palette = self.palette();
                let icon = Some(self.icon(palette, frame));
                let _ = if self.0.template[palette] {
                    tray.set_icon_templated(icon)
                } else {
                    tray.set_icon(icon)
                };
            }
            frame = (frame + 1) % PULSE_LEVELS.len();
            thread::sleep(PULSE_INTERVAL);
        }
    }

    fn palette(&self) -> usize {
        combined_palette(
            palette_from_u8(self.0.palette.load(Ordering::SeqCst)),
            AgentAttention::from_u8(self.0.agent.load(Ordering::SeqCst)),
        ) as usize
    }

    fn icon(&self, palette: usize, frame: usize) -> Image<'_> {
        Image::new(
            &self.0.frames[palette][frame],
            BASE_ICON.width(),
            BASE_ICON.height(),
        )
    }
}

/// The tray menu's bridge line. Prefixed "SSH bridge" because the menu also
/// shows whether Mullion itself runs on this computer.
pub fn menu_text(label: &str) -> String {
    format!("SSH bridge: {label}")
}

/// Pre-renders the pulse frames for `palette` and whether they are a macOS
/// template image. Off macOS, and for Attention on macOS, the status tile is
/// coloured; every other macOS state is a white-on-alpha template whose status
/// is carried by the tile's opacity alone.
fn palette_frames(base: &Image<'_>, palette: Palette, macos: bool) -> (Vec<Vec<u8>>, bool) {
    let frames = |image: &Image<'_>, color: [u8; 3], levels: [u8; 8]| {
        levels
            .iter()
            .map(|level| recolor_status_tile(image, color, *level))
            .collect()
    };
    let color = COLORS[palette as usize];
    if !macos {
        return (frames(base, color, PULSE_LEVELS), false);
    }
    match palette {
        Palette::Attention => {
            let grey = fill_rgb(base, ATTENTION_NEUTRAL);
            let grey = Image::new(&grey, base.width(), base.height());
            (frames(&grey, color, PULSE_LEVELS), false)
        }
        _ => {
            let white = fill_rgb(base, WHITE);
            let white = Image::new(&white, base.width(), base.height());
            let levels = match palette {
                Palette::Connected => CONNECTED_TEMPLATE_LEVELS,
                Palette::Transitional => PULSE_LEVELS,
                _ => [INACTIVE_TEMPLATE_LEVEL; 8],
            };
            (frames(&white, WHITE, levels), true)
        }
    }
}

/// Replaces the colour of every pixel, keeping its alpha.
fn fill_rgb(base: &Image<'_>, color: [u8; 3]) -> Vec<u8> {
    let mut pixels = base.rgba().to_vec();
    for offset in (0..pixels.len()).step_by(4) {
        pixels[offset..offset + 3].copy_from_slice(&color);
    }
    pixels
}

fn recolor_status_tile(base: &Image<'_>, color: [u8; 3], opacity: u8) -> Vec<u8> {
    let mut pixels = base.rgba().to_vec();
    let width = base.width() as usize;
    let height = base.height() as usize;
    for y in height / 2..height {
        for x in width / 2..width {
            let offset = (y * width + x) * 4;
            if pixels[offset + 3] == 0 {
                continue;
            }
            pixels[offset..offset + 3].copy_from_slice(&color);
            pixels[offset + 3] = ((u16::from(pixels[offset + 3]) * u16::from(opacity)) / 255) as u8;
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_bridge_state_to_the_expected_semantics() {
        let cases = [
            (
                BridgeState::Connected,
                Palette::Connected,
                "Bridge connected",
            ),
            (
                BridgeState::Starting,
                Palette::Transitional,
                "Starting bridge",
            ),
            (
                BridgeState::Reconnecting,
                Palette::Transitional,
                "Reconnecting",
            ),
            (
                BridgeState::AgentUnavailable,
                Palette::Attention,
                "SSH agent unavailable",
            ),
            (
                BridgeState::NeedsPairing,
                Palette::Attention,
                "Pairing required",
            ),
            (
                BridgeState::Error,
                Palette::Attention,
                "Bridge needs attention",
            ),
            (BridgeState::Unpaired, Palette::Inactive, "Ready to pair"),
            (BridgeState::Paused, Palette::Inactive, "Bridge paused"),
        ];

        for (state, palette, label) in cases {
            assert_eq!(
                Presentation::for_state(&state),
                Presentation { palette, label }
            );
        }
    }

    #[test]
    fn only_the_lower_right_status_tile_changes_between_frames() {
        let base = Image::new(
            &[1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255],
            2,
            2,
        );
        let dim = recolor_status_tile(&base, [100, 150, 200], 64);
        let bright = recolor_status_tile(&base, [100, 150, 200], 255);

        assert_eq!(&dim[..12], &base.rgba()[..12]);
        assert_eq!(&bright[..12], &base.rgba()[..12]);
        assert_ne!(&dim[12..], &bright[12..]);
    }

    #[test]
    fn status_tile_spans_the_selected_opacity_range_with_stable_rgb() {
        let base = Image::new(&[9, 8, 7, 255], 1, 1);
        let frames: Vec<_> = PULSE_LEVELS
            .iter()
            .map(|opacity| {
                recolor_status_tile(&base, COLORS[Palette::Connected as usize], *opacity)
            })
            .collect();

        assert_eq!(
            frames.iter().map(|frame| frame[3]).collect::<Vec<_>>(),
            PULSE_LEVELS
        );
        assert!(frames
            .iter()
            .all(|frame| frame[..3] == COLORS[Palette::Connected as usize]));
    }

    fn checker() -> Image<'static> {
        // 2x2: three opaque tiles and a half-transparent lower-right one.
        Image::new(
            &[1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 128],
            2,
            2,
        )
    }

    #[test]
    fn macos_template_frames_are_white_with_alpha_preserved_outside_the_status_tile() {
        let base = checker();
        for palette in [Palette::Connected, Palette::Transitional, Palette::Inactive] {
            let (frames, template) = palette_frames(&base, palette, true);
            assert!(template);
            assert_eq!(frames.len(), PULSE_LEVELS.len());
            for frame in &frames {
                for offset in (0..frame.len()).step_by(4) {
                    assert_eq!(frame[offset..offset + 3], WHITE);
                }
                assert_eq!(
                    frame.iter().skip(3).step_by(4).take(3).collect::<Vec<_>>(),
                    [&255, &255, &255]
                );
            }
        }
    }

    #[test]
    fn macos_template_status_is_carried_by_the_status_tile_alpha() {
        let base = checker();
        let tile_alpha = |palette| -> Vec<u8> {
            palette_frames(&base, palette, true)
                .0
                .iter()
                .map(|frame| frame[15])
                .collect()
        };

        assert_eq!(tile_alpha(Palette::Connected), [128; 8]);
        assert!(tile_alpha(Palette::Transitional)
            .windows(2)
            .any(|pair| pair[0] != pair[1]));
        assert!(tile_alpha(Palette::Inactive)
            .iter()
            .all(|alpha| *alpha < 128 && *alpha == tile_alpha(Palette::Inactive)[0]));
    }

    #[test]
    fn macos_attention_is_a_coloured_non_template_with_readable_neutral_tiles() {
        let (frames, template) = palette_frames(&checker(), Palette::Attention, true);

        assert!(!template);
        assert_eq!(frames.len(), PULSE_LEVELS.len());
        for frame in &frames {
            assert_eq!(frame[..3], ATTENTION_NEUTRAL);
            assert_eq!(frame[12..15], COLORS[Palette::Attention as usize]);
        }
    }

    #[test]
    fn other_platforms_keep_the_coloured_icon_for_every_palette() {
        let base = checker();
        for palette in PALETTES {
            let (frames, template) = palette_frames(&base, palette, false);
            assert!(!template);
            assert_eq!(&frames[0][..12], &base.rgba()[..12]);
            assert_eq!(frames[0][12..15], COLORS[palette as usize]);
        }
    }

    #[test]
    fn the_icon_shows_the_more_urgent_of_bridge_and_agent() {
        use AgentAttention::*;
        let cases = [
            (Palette::Inactive, Quiet, Palette::Inactive),
            (Palette::Inactive, Connected, Palette::Connected),
            (Palette::Connected, Connected, Palette::Connected),
            (Palette::Connected, UpdateAvailable, Palette::Transitional),
            (Palette::Inactive, UpdateAvailable, Palette::Transitional),
            (Palette::Connected, Disconnected, Palette::Attention),
            (Palette::Inactive, Disconnected, Palette::Attention),
            (Palette::Transitional, Connected, Palette::Transitional),
            (Palette::Attention, Connected, Palette::Attention),
            (Palette::Attention, UpdateAvailable, Palette::Attention),
        ];
        for (bridge, agent, expected) in cases {
            assert_eq!(
                combined_palette(bridge, agent),
                expected,
                "{bridge:?} + {agent:?}"
            );
        }
        for attention in [Quiet, Connected, UpdateAvailable, Disconnected] {
            assert_eq!(AgentAttention::from_u8(attention as u8), attention);
        }
        assert_eq!(Disconnected.tooltip_suffix(), " · Mullion disconnected");
        assert_eq!(
            UpdateAvailable.tooltip_suffix(),
            " · Mullion update available"
        );
        assert_eq!(Connected.tooltip_suffix(), "");
        for palette in PALETTES {
            assert_eq!(palette_from_u8(palette as u8), palette);
        }
    }

    #[test]
    fn the_menu_line_names_the_ssh_bridge() {
        assert_eq!(menu_text("Bridge paused"), "SSH bridge: Bridge paused");
        assert_eq!(
            menu_text(Presentation::for_state(&BridgeState::Unpaired).label),
            "SSH bridge: Ready to pair"
        );
    }

    #[test]
    fn palettes_are_listed_in_discriminant_order() {
        for (index, palette) in PALETTES.iter().enumerate() {
            assert_eq!(*palette as usize, index);
        }
    }

    #[test]
    fn every_bridge_state_selects_its_intended_status_color() {
        let cases = [
            (BridgeState::Connected, COLORS[0]),
            (BridgeState::Starting, COLORS[1]),
            (BridgeState::Reconnecting, COLORS[1]),
            (BridgeState::AgentUnavailable, COLORS[2]),
            (BridgeState::NeedsPairing, COLORS[2]),
            (BridgeState::Error, COLORS[2]),
            (BridgeState::Unpaired, COLORS[3]),
            (BridgeState::Paused, COLORS[3]),
        ];

        for (state, color) in cases {
            let presentation = Presentation::for_state(&state);
            assert_eq!(COLORS[presentation.palette as usize], color);
        }
    }
}

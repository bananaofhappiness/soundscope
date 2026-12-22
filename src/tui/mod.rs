//! This module contains the implementation of the terminal user interface (TUI) used to display audio analysis results.
//! It uses `ratatui` under the hood.
#[cfg(target_os = "macos")]
use crate::system_sound_capture;
use crate::{
    analyzer::{self, Analyzer, WaveformEnvelope},
    audio_capture::{self, AudioDevice, list_input_devices},
    audio_player::{AudioFile, PlayerCommand},
    builtin_themes::{self, list_themes},
    ring_buffer::RingBuffer,
    system_sound_capture::SYSTEM_TAP_DEVICE_NAME,
    tui::{
        lufs::Lufs,
        spectrum::{SPECTRUM_TARGET_DBFS, Spectrum},
    },
};
use cpal::{Stream, traits::StreamTrait as _};
use crossbeam::channel::{Receiver, Sender};
use crossterm::event::KeyEvent;
use eyre::{Result, eyre};
use ratatui::{
    DefaultTerminal,
    crossterm::event::{Event, KeyCode, MouseEvent, MouseEventKind, poll, read},
    layout::Flex,
    prelude::*,
    style::{Style, Styled, Stylize},
    text::{ToLine, ToSpan},
    widgets::{
        Block, BorderType, Cell, Clear, FrameExt, List, ListItem, ListState, Paragraph, Row, Table,
        TableState, Wrap,
    },
};
use ratatui_explorer::{FileExplorer, FileExplorerBuilder};
use rodio::Source;
use std::path::Path;
use std::{
    fmt::Display,
    fs::{self, File},
    io::Read,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

mod lufs;
mod spectrum;
pub mod theme;
pub mod waveform;

use theme::Theme;
use waveform::WaveForm;

/// Files with extensions listed here will be shown in the explorer
const SUPPORTED_FORMATS: [&str; 22] = [
    "wav", "wave", "aiff", "aif", "flac", // Uncompressed / Lossless
    "mp3", "mp2", "mp1", "mpa", "aac", // MPEG Audio
    "m4a", "m4b", "mp4", "m4r", "m4p", // MP4 / M4A Family (AAC / ALAC)
    "ogg", "oga", "ogv", // OGG Family
    "caf", "alac", // Apple formats
    "theme", "toml", // Theme file
];

enum PopupState {
    None,
    InExplorer,
    InDeviceList,
    InThemesList,
    InHelpMessage,
    InInfo,
    InSettings,
    InReleaseNotes,
}

bitflags::bitflags! {
    struct ShowWindow: u8 {
        const SPECTRUM = 1 << 0;
        const LOUDNESS = 1 << 1;
        const WAVEFORM = 1 << 2;
    }
}

impl Default for ShowWindow {
    fn default() -> Self {
        Self::SPECTRUM | Self::LOUDNESS | Self::WAVEFORM
    }
}

/// Settings like showing/hiding UI elements.
struct UI {
    theme: Theme,
    show_window: ShowWindow,
    popup_state: PopupState,
    error_text: String,
    error_timer: Option<Instant>,
    /// Used to be able to hover spectrum to get more precise frequencies
    chart_rect: Option<Rect>,
    /// Track if render is needed to avoid unnecessary redraws
    needs_render: bool,
    /// Selected theme index in themes list
    selected_theme: ListState,
    /// Selected device index in devices list
    selected_device: ListState,
    /// Selected device index in devices list
    selected_setting: TableState,
}

impl Default for UI {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            popup_state: PopupState::None,
            show_window: ShowWindow::default(),
            error_text: String::new(),
            error_timer: None,
            chart_rect: None,
            needs_render: true,
            selected_theme: ListState::default().with_selected(Some(0)),
            selected_device: ListState::default().with_selected(Some(0)),
            selected_setting: TableState::default().with_selected(Some(0)),
        }
    }
}

/// Mode of the [App]. Currently, only Player and Microphone are supported.
#[derive(Clone, Copy, Default)]
pub enum Mode {
    #[default]
    Player,
    Microphone,
    #[allow(dead_code)]
    System,
}

impl Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mode::Player => write!(f, "Player"),
            Mode::Microphone => write!(f, "Microphone"),
            Mode::System => write!(f, "System"),
        }
    }
}

impl Mode {
    /// Index into per-mode state, e.g. `WaveForm::windows`.
    fn index(self) -> usize {
        match self {
            Mode::Player => 0,
            Mode::Microphone => 1,
            Mode::System => 2,
        }
    }
}

/// Settings.
pub struct Settings {
    mode: Mode,
    selected_device_index: Option<usize>,
    /// Zen mode (no borders)
    zen: bool,
    spectrum_lower_bound: f64,
    spectrum_upper_bound: f64,
    /// Version whose release notes the user has already dismissed.
    /// `None` when the user hasn't dismissed them yet (or when they come
    /// from a state file written by an older version).
    release_notes_seen_version: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            selected_device_index: None,
            zen: false,
            spectrum_lower_bound: -100.,
            spectrum_upper_bound: -18.0,
            release_notes_seen_version: None,
        }
    }
}

impl Settings {
    /// Whether the release notes of the running version still need to be
    /// shown. Compared against the crate version, so the notes are shown
    /// again on the first launch after an update.
    fn should_show_release_notes(&self) -> bool {
        self.release_notes_seen_version.as_deref() != Some(env!("CARGO_PKG_VERSION"))
    }

    /// Remember that the user has dismissed the release notes of the
    /// running version.
    fn mark_release_notes_seen(&mut self) {
        self.release_notes_seen_version = Some(env!("CARGO_PKG_VERSION").to_owned());
    }
}

struct DeviceData {
    channels: u16,
}

/// `App` contains the necessary components for the application like senders, receivers, [`AudioFile`] data, [`UIsettings`].
struct App {
    /// Audio file which is loaded into the player.
    audio_file: Option<AudioFile>,
    /// If file is not selected, the app crashes when you try to play it.
    /// It is easier to use this bool instead of Option<AudioFile> because
    /// we would always have to check if it is not None. But it can be None only before
    /// the first file is selected.
    is_playing_audio: bool,
    audio_file_rx: Receiver<AudioFile>,
    /// [`RingBuffer`] used to store the latest captured samples of a microphone.
    microphone_ringbuffer: Arc<RingBuffer>,
    /// The stream that captures the audio through input device
    microphone_capture_stream: Option<Stream>,
    last_captured_samples_from_ring_buffer: Vec<f32>,
    /// [`RingBuffer`] used to store the latest captured samples of system sound.
    system_sound_ringbuffer: Arc<RingBuffer>,
    /// The stream that captures system audio
    system_sound_capture_stream: Option<Stream>,
    /// Sends commands like pause and play to the player.
    player_command_tx: Sender<PlayerCommand>,
    /// Gets playback position of an audio file when the mode is player
    /// for an analyzer to know what samples to analyze.
    playback_position_rx: Receiver<usize>,
    /// Gets errors to display them afterwards.
    error_rx: Receiver<String>,
    /// Used to get LUFS of an audio file.
    file_analyzer: Analyzer,
    /// Used to get LUFS of microphone input.
    device_analyzer: Analyzer,
    /// Used to get LUFS of system sound.
    system_sound_analyzer: Analyzer,
    /// Device data like channels of the microphone input device
    device_data: DeviceData,
    /// Device data like channels of the system sound capture device
    system_device_data: DeviceData,

    // Charts data
    /// Data used to render spectrum chart.
    spectrum: Spectrum,
    /// Data used to render waveform.
    waveform: WaveForm,
    /// Min/max envelope of the whole audio file, used to fill the waveform
    /// without rescanning its window. Built lazily, reset when a new file
    /// is loaded.
    waveform_envelope: Option<WaveformEnvelope>,
    settings: Settings,
    lufs: Lufs,
    //UI
    explorer: FileExplorer,
    ui: UI,
    /// Used to conviniently return to current directory when opening an explorer
    current_directory: PathBuf,
    /// Used to print info about spectrum chart when it's hovered
    mouse_position: Option<(u16, u16)>,
}

macro_rules! table_row {
    ($key:expr, $value:expr, $hl:expr) => {
        Row::new(vec![
            Cell::new($key.to_line().style($hl).centered()),
            Cell::new($value.to_span()),
        ])
    };
    ($key:expr, $value:expr, $hl:expr, $align:ident) => {
        Row::new(vec![
            Cell::new($key.to_line().style($hl).$align()),
            Cell::new($value.to_span()),
        ])
    };
    ($key:expr, $value:expr, $hl:expr, $align:ident, $align_value:ident) => {
        Row::new(vec![
            Cell::new($key.to_line().style($hl).$align()),
            Cell::new($value.to_span().$align_value()),
        ])
    };
}

impl App {
    fn new(
        audio_file: Option<AudioFile>,
        player_command_tx: Sender<PlayerCommand>,
        audio_file_rx: Receiver<AudioFile>,
        playback_position_rx: Receiver<usize>,
        error_rx: Receiver<String>,
    ) -> Result<Self> {
        let microphone_ringbuffer = Arc::new(RingBuffer::new());
        let system_sound_ringbuffer = Arc::new(RingBuffer::new());
        let last_captured_samples_from_ring_buffer = Vec::new();
        Ok(Self {
            audio_file,
            is_playing_audio: false,
            audio_file_rx,
            microphone_ringbuffer,
            system_sound_ringbuffer,
            last_captured_samples_from_ring_buffer,
            microphone_capture_stream: None,
            system_sound_capture_stream: None,
            player_command_tx,
            playback_position_rx,
            error_rx,
            file_analyzer: Analyzer::default(),
            device_analyzer: Analyzer::default(),
            system_sound_analyzer: Analyzer::default(),
            device_data: DeviceData { channels: 2 },
            system_device_data: DeviceData { channels: 2 },
            spectrum: Spectrum::default(),
            waveform: WaveForm::default(),
            waveform_envelope: None,
            lufs: Lufs::default(),
            settings: Settings::default(),
            explorer: FileExplorerBuilder::build_with_theme(
                ratatui_explorer::Theme::default()
                    .with_block(Block::bordered().border_type(BorderType::Rounded)),
            )?,
            ui: UI::default(),
            current_directory: PathBuf::from(""),
            mouse_position: None,
        })
    }

    fn set_theme(&mut self, theme: Theme) {
        // define styles
        let s = Style::default()
            .bg(theme.explorer.background.unwrap())
            .fg(theme.explorer.borders.unwrap());
        let is = s.fg(theme.explorer.item_foreground.unwrap());
        let ihl = s.fg(theme.explorer.highlight_item_foreground.unwrap());
        let ds = s.fg(theme.explorer.dir_foreground.unwrap()).bold();
        let dhl = s
            .fg(theme.explorer.highlight_dir_foreground.unwrap())
            .bold();
        let explorer_theme = ratatui_explorer::Theme::default()
            .with_style(s)
            .with_item_style(is)
            .with_highlight_item_style(ihl)
            .with_dir_style(ds)
            .with_highlight_dir_style(dhl)
            .add_default_title()
            .with_block(Block::bordered().border_type(BorderType::Rounded));
        self.explorer.set_theme(explorer_theme);
        self.ui.theme = theme;
        self.ui.needs_render = true;
    }

    /// The function used to draw the UI.
    fn draw(&mut self, f: &mut Frame) {
        // split the area into waveform part and charts parts
        let area = f.area();
        // make the background black
        let background = Paragraph::new("").style(Style::new().bg(self.ui.theme.global.background));
        f.render_widget(background, area);

        // if we should show top window (waveform)
        let top_constraint = if self.ui.show_window.contains(ShowWindow::WAVEFORM) {
            if self
                .ui
                .show_window
                .intersects(ShowWindow::SPECTRUM | ShowWindow::LOUDNESS)
            {
                Constraint::Percentage(30)
            } else {
                Constraint::Percentage(100)
            }
        } else {
            Constraint::Length(0)
        };

        // if we should show bottom windows (spectrum & lufs)
        let bottom_constraint = if self
            .ui
            .show_window
            .intersects(ShowWindow::SPECTRUM | ShowWindow::LOUDNESS)
        {
            if self.ui.show_window.contains(ShowWindow::WAVEFORM) {
                Constraint::Percentage(70)
            } else {
                Constraint::Percentage(100)
            }
        } else {
            Constraint::Length(0)
        };

        // devide frame into top and bottom windows
        let vertical_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([top_constraint, bottom_constraint])
            .split(area);

        if self.ui.show_window.contains(ShowWindow::WAVEFORM) {
            self.waveform.render(
                f,
                vertical_chunks[0],
                &self.ui.theme.waveform,
                self.audio_file.as_ref().map(|f| f.data.as_ref()),
                &self.settings,
            );
        }

        // draw bottom windows
        if self
            .ui
            .show_window
            .intersects(ShowWindow::SPECTRUM | ShowWindow::LOUDNESS)
        {
            // if we should split bottom part to lufs and spectrum
            // or fill the bottom part with only 1 of them
            let left_constraint = if self.ui.show_window.contains(ShowWindow::SPECTRUM) {
                Constraint::Min(0)
            } else {
                Constraint::Length(0)
            };
            let right_constraint = if self.ui.show_window.contains(ShowWindow::LOUDNESS) {
                Constraint::Min(0)
            } else {
                Constraint::Length(0)
            };

            let horizontal_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([left_constraint, right_constraint])
                .split(vertical_chunks[1]);

            if self.ui.show_window.contains(ShowWindow::SPECTRUM) {
                self.ui.chart_rect = Some(horizontal_chunks[0]);
                self.spectrum.render(
                    f,
                    horizontal_chunks[0],
                    &self.ui.theme.spectrum,
                    &self.settings,
                );
                if let Some((x, y)) = self.mouse_position {
                    self.render_spectrum_info(f, x, y);
                }
            }
            let analyzer = match self.settings.mode {
                Mode::Player => &mut self.file_analyzer,
                Mode::Microphone => &mut self.device_analyzer,
                Mode::System => &mut self.system_sound_analyzer,
            };
            if self.ui.show_window.contains(ShowWindow::LOUDNESS)
                && let Err(err) = self.lufs.render(
                    f,
                    horizontal_chunks[1],
                    &self.ui.theme.loudness,
                    analyzer,
                    &self.settings.zen,
                )
            {
                self.handle_error(format!("Error while computing loudness: {err}"));
            }
        }

        if self.ui.show_window.is_empty() {
            self.render_empty_window(f, area);
        }

        // render error
        if let Ok(err) = self.error_rx.try_recv() {
            self.ui.error_text = err;
            self.ui.error_timer = Some(std::time::Instant::now());
        }
        self.render_error_message(f);

        match self.ui.popup_state {
            PopupState::InExplorer => {
                let area = Self::get_popup_area_with_percentage(area, 50, 70);
                f.render_widget(Clear, area);
                f.render_widget_ref(self.explorer.widget(), area);
            }
            PopupState::InDeviceList => self.render_devices_list(f),
            PopupState::InThemesList => self.render_themes_list(f),
            PopupState::InHelpMessage => self.render_help_message(f),
            PopupState::InInfo => self.render_info(f),
            PopupState::InSettings => self.render_settings(f),
            PopupState::InReleaseNotes => self.show_release_notes(f),
            PopupState::None => (),
        }
    }

    fn render_empty_window(&mut self, frame: &mut Frame, area: Rect) {
        let s = Style::default().bg(self.ui.theme.global.background).fg(self
            .ui
            .theme
            .global
            .foreground);

        let background = Paragraph::new("").style(s);
        frame.render_widget(background, area);

        let popout_area = Self::get_popup_area_with_lenght(frame.area(), 6, 30);
        frame.render_widget(Clear, popout_area);

        let paragraph = Paragraph::new(vec![
            "No open windows!".to_line().centered(),
            "1 | Toggle waveform".to_line().centered(),
            "2 | Toggle spectrum".to_line().centered(),
            "3 | Toggle loudness".to_line().centered(),
        ])
        .block(Block::bordered().border_type(BorderType::Rounded))
        .style(s);

        frame.render_widget(paragraph, popout_area);

        let big_text_area = Self::get_popup_area_with_lenght(frame.area(), 22, 100);
        let big_text = tui_big_text::BigText::builder()
            .pixel_size(tui_big_text::PixelSize::Full)
            .style(s)
            .centered()
            .lines(vec!["Soundscope".to_line()])
            .build();
        frame.render_widget(big_text, big_text_area);
    }

    fn render_devices_list(&mut self, f: &mut Frame) {
        let s = Style::default()
            .fg(self.ui.theme.devices.foreground.unwrap())
            .bg(self.ui.theme.devices.background.unwrap());
        let bd = s.fg(self.ui.theme.devices.borders.unwrap());
        let hl = s.fg(self.ui.theme.devices.highlight.unwrap());
        let area = Self::get_popup_area_with_percentage(f.area(), 20, 30);
        f.render_widget(Clear, area);
        let devs = list_input_devices();
        let mut device_number_offset = 1;
        let list_items: Vec<ListItem> = devs
            .iter()
            .enumerate()
            .filter_map(|(i, (name, _dev))| {
                if name == SYSTEM_TAP_DEVICE_NAME {
                    device_number_offset -= 1;
                    return None;
                }
                let num = format!("[{}]", i + device_number_offset);
                let name = format!(" {name}");
                let is_selected = i == self.ui.selected_device.selected().unwrap_or(0);

                let item_style = if is_selected {
                    hl.bg(self.ui.theme.devices.background.unwrap())
                } else {
                    s
                };

                let num = num.bold().reset().style(item_style);
                let name = name.bold().reset().style(item_style);
                Some(ListItem::from(num + name))
            })
            .collect();
        let list = List::new(list_items).style(s).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title("Devices")
                .style(bd),
        );

        f.render_stateful_widget(list, area, &mut self.ui.selected_device);
    }

    fn render_themes_list(&mut self, f: &mut Frame) {
        let s = Style::default()
            .fg(self.ui.theme.themes_list.foreground.unwrap())
            .bg(self.ui.theme.themes_list.background.unwrap());
        let bd = s.fg(self.ui.theme.themes_list.borders.unwrap());
        let hl = s.fg(self.ui.theme.themes_list.highlight.unwrap());
        let area = Self::get_popup_area_with_lenght(f.area(), 21, 40);
        f.render_widget(Clear, area);

        let themes = builtin_themes::list_themes();

        let mut list_items: Vec<ListItem> = themes
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let num = format!("[{}]", i + 1);
                let name = format!(" {name}");
                let is_selected = i + 1 == self.ui.selected_theme.selected().unwrap_or(0);

                let item_style = if is_selected {
                    hl.bg(self.ui.theme.themes_list.background.unwrap())
                } else {
                    s
                };

                let num = num.bold().reset().style(item_style);
                let name = name.bold().reset().style(item_style);
                ListItem::from(num + name)
            })
            .collect();

        // Add Default Theme option at the beginning
        let default_num = "[0]".to_string();
        let default_name = " Default Theme";
        let is_default_selected = self.ui.selected_theme.selected().unwrap_or(0) == 0;

        let default_style = if is_default_selected {
            hl.bg(self.ui.theme.themes_list.background.unwrap())
        } else {
            s
        };

        let default_num = default_num.bold().reset().style(default_style);
        let default_name = default_name.bold().reset().style(default_style);
        list_items.insert(0, ListItem::from(default_num + default_name));

        // Add Custom Theme option at the end
        let custom_num = format!("[{}]", themes.len() + 1);
        let custom_name = " Custom Theme";
        let is_custom_selected = themes.len() + 1 == self.ui.selected_theme.selected().unwrap_or(0);

        let custom_style = if is_custom_selected {
            hl.bg(self.ui.theme.themes_list.background.unwrap())
        } else {
            s
        };

        let custom_num = custom_num.bold().reset().style(custom_style);
        let custom_name = custom_name.bold().reset().style(custom_style);
        list_items.push(ListItem::from(custom_num + custom_name));

        let list = List::new(list_items).style(s).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title("Themes")
                .style(bd),
        );

        f.render_stateful_widget(list, area, &mut self.ui.selected_theme);
    }

    fn render_spectrum_info(&self, f: &mut Frame<'_>, x: u16, y: u16) {
        let rect_width = self.ui.chart_rect.unwrap().width;
        let rect_height = self.ui.chart_rect.unwrap().height;

        let left_bound = 8;
        let right_bound = rect_width - 1;
        let upper_bound = self.ui.chart_rect.unwrap().y + 1;
        let lower_bound = upper_bound + rect_height - 4;

        let (hz, db) = Self::map_mouse_position_to_chart_point(
            u16::saturating_sub(x, left_bound),
            u16::saturating_sub(right_bound, left_bound),
            u16::saturating_sub(y, upper_bound),
            u16::saturating_sub(lower_bound, upper_bound),
            self.settings.spectrum_upper_bound,
            self.settings.spectrum_lower_bound,
        );
        let hz_text = format!("{hz:.2} Hz");
        let db_text = format!("{db:.2} Db");

        let width = hz_text.len().max(db_text.len()) as u16 + 2;
        let height = 4;

        let text = db_text + "\n" + &hz_text;

        let x = u16::min(x, right_bound - width) + 1;
        let y = u16::min(y, lower_bound - height) + 1;
        let area = Rect::new(x, y, width, height);
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(text).block(
                Block::bordered().border_type(BorderType::Rounded).style(
                    Style::default().fg(self.ui.theme.global.foreground).bg(self
                        .ui
                        .theme
                        .global
                        .background),
                ),
            ),
            area,
        );
    }

    fn receive_audio_file(&mut self, audio_file: AudioFile) {
        if audio_file.data.duration.as_secs_f64() < 15.
            && matches!(self.settings.mode, Mode::Player)
        {
            self.waveform.window = audio_file.data.duration.as_secs().max(1) as usize;
        }
        if let Err(err) = self
            .file_analyzer
            .create_loudness_meter(audio_file.channels() as u32, audio_file.sample_rate())
        {
            self.handle_error(format!(
                "Could not create an analyzer for an audio file: {err}"
            ));
        }

        // Calculate gain compensation to normalize track to target LUFS
        if let Some(integrated_lufs) = self
            .file_analyzer
            .calculate_integrated_lufs(audio_file.channels() as u32, &audio_file.data.samples)
        {
            let gain_db = SPECTRUM_TARGET_DBFS - integrated_lufs as f32;
            self.spectrum.gain_compensation = gain_db;
        } else {
            self.spectrum.gain_compensation = 0.0;
        }
        self.audio_file = Some(audio_file);
        // the envelope gets rebuilt from the new samples on the next update
        self.waveform_envelope = None;
        self.update_waveform_data(0);
    }

    /// The main loop
    fn run(mut self, mut terminal: DefaultTerminal, startup_file: Option<PathBuf>) -> Result<()> {
        // apply current theme if current_theme file exists
        // if it doesn't, don't create a config dir, as it used to be before.
        if let Some(mut path) = config_dir() {
            path.push("soundscope");
            let current_theme_file = path.join("current_theme");
            if current_theme_file.exists() {
                self.apply_current_theme(&path, &current_theme_file);
            } else {
                let mut theme = Theme::default();
                theme.apply_global_as_default();
                self.set_theme(theme);
            }

            let state_file = path.join("state");
            if state_file.exists() {
                self.load_state(&state_file, startup_file.is_some());
            }
        } else {
            self.handle_error("Config directory does not exist. Could not load theme.".to_string());
            let mut theme = Theme::default();
            theme.apply_global_as_default();
            self.set_theme(theme);
        }

        self.current_directory = self.explorer.cwd().clone();
        self.explorer.set_filter_map(|file| {
            let keep = match file.path.extension() {
                Some(extension) => {
                    let extension = extension.to_str().unwrap_or_default();
                    SUPPORTED_FORMATS.contains(&extension)
                }
                None => file.is_dir,
            };

            if keep { Some(file) } else { None }
        })?;

        if let Err(err) = self.connect_system_tap_device() {
            self.handle_error(format!(
                "Couldn't connect to system sound capture device: {err}"
            ));
        }

        // blocking audio file receiver
        // blocking to ensure that audio file is loaded
        // before we render TUI, so that waveform is rendered correctly
        if let Some(f) = startup_file {
            self.select_audio_file(f);
            terminal.draw(|f| self.draw(f))?;
        }

        if self.settings.should_show_release_notes() {
            self.ui.popup_state = PopupState::InReleaseNotes;
        }

        terminal.draw(|f| self.draw(f))?;

        loop {
            std::thread::sleep(Duration::from_millis(8));
            self.ui.needs_render = false;

            let latest_playback_position = self.drain_playback_position();

            match self.settings.mode {
                Mode::Player => {
                    if let Some(pos) = latest_playback_position
                        && self.audio_file.is_some()
                    {
                        let prev_playhead = self.waveform.playhead;
                        self.analyze_audio_file_samples(pos);
                        // render only if playhead position changed
                        self.ui.needs_render = prev_playhead != self.waveform.playhead;
                    }
                }
                Mode::Microphone | Mode::System => {
                    self.analyze_microphone_input();
                    self.ui.needs_render = true; // Always render in microphone mode
                }
            }

            self.refill_blanked_waveform();

            // check if flashing controls need update (timers)
            let t = 100; // flash duration in ms
            let left_arrow_flash = self
                .waveform
                .timer
                .left_arrow
                .map(|timer| timer.elapsed().as_millis());
            let right_arrow_flash = self
                .waveform
                .timer
                .right_arrow
                .map(|timer| timer.elapsed().as_millis());
            let plus_sign_flash = self
                .waveform
                .timer
                .plus_sign
                .map(|timer| timer.elapsed().as_millis());
            let minus_sign_flash = self
                .waveform
                .timer
                .minus_sign
                .map(|timer| timer.elapsed().as_millis());

            // render if currently flashing or just stopped flashing (was <t, now >=t)
            let needs_flash_update = left_arrow_flash.is_some_and(|ms| ms < t)
                || right_arrow_flash.is_some_and(|ms| ms < t)
                || plus_sign_flash.is_some_and(|ms| ms < t)
                || minus_sign_flash.is_some_and(|ms| ms < t);

            if needs_flash_update {
                self.ui.needs_render = true;
            }

            // clean up expired timers and trigger final render
            let mut timers_need_cleanup = false;
            if left_arrow_flash.is_some_and(|ms| ms >= t) {
                self.waveform.timer.left_arrow = None;
                timers_need_cleanup = true;
            }
            if right_arrow_flash.is_some_and(|ms| ms >= t) {
                self.waveform.timer.right_arrow = None;
                timers_need_cleanup = true;
            }
            if plus_sign_flash.is_some_and(|ms| ms >= t) {
                self.waveform.timer.plus_sign = None;
                timers_need_cleanup = true;
            }
            if minus_sign_flash.is_some_and(|ms| ms >= t) {
                self.waveform.timer.minus_sign = None;
                timers_need_cleanup = true;
            }

            if timers_need_cleanup {
                self.ui.needs_render = true;
            }

            // check if error message needs update
            if self
                .ui
                .error_timer
                .is_some_and(|timer| timer.elapsed().as_millis() < 5000)
            {
                self.ui.needs_render = true;
            }

            // clean up expired error timer and trigger final render
            if self
                .ui
                .error_timer
                .is_some_and(|timer| timer.elapsed().as_millis() >= 5000)
            {
                self.ui.error_timer = None;
                self.ui.needs_render = true;
            }

            // event reader
            if poll(Duration::from_micros(1))? {
                let event = match read() {
                    Ok(event) => event,
                    Err(err) => {
                        self.handle_error(format!("Error reading event: {err}"));
                        continue;
                    }
                };

                self.ui.needs_render = true;

                match (&self.ui.popup_state, &event) {
                    (PopupState::InExplorer, Event::Key(key)) => {
                        // i don't like that it takes event, but others take key, but whatever
                        self.explorer.handle(&event)?;
                        self.handle_explorer_input(key);
                        self.ui.needs_render = true;
                    }
                    (PopupState::InDeviceList, Event::Key(key)) => {
                        self.handle_device_list_input(key);
                        self.ui.needs_render = true;
                    }
                    (PopupState::InThemesList, Event::Key(key)) => {
                        self.handle_themes_list_input(key);
                        self.ui.needs_render = true;
                    }
                    (PopupState::InHelpMessage, Event::Key(key)) => {
                        if key.code == KeyCode::Char('q')
                            || key.code == KeyCode::Char('h')
                            || key.code == KeyCode::Esc
                            || key.code == KeyCode::F(1)
                        {
                            self.ui.popup_state = PopupState::None;
                        }
                        self.ui.needs_render = true;
                    }
                    (PopupState::InInfo, Event::Key(key)) => {
                        if key.code == KeyCode::Char('q') || key.code == KeyCode::Esc {
                            self.ui.popup_state = PopupState::None;
                        }
                        self.ui.needs_render = true;
                    }
                    (PopupState::InSettings, Event::Key(key)) => self.handle_settings_input(key),
                    (PopupState::InReleaseNotes, Event::Key(key)) => {
                        if key.code == KeyCode::Char('q') || key.code == KeyCode::Esc {
                            self.ui.popup_state = PopupState::None;
                        }
                        if key.code == KeyCode::Enter {
                            self.settings.mark_release_notes_seen();
                            self.ui.popup_state = PopupState::None;
                        }
                    }
                    (PopupState::None, Event::Key(key)) => {
                        if key.code == KeyCode::Char('q') || key.code == KeyCode::Esc {
                            self.player_command_tx.send(PlayerCommand::Quit)?;
                            self.save_state();
                            return Ok(());
                        }
                        self.handle_input(key);
                        self.ui.needs_render = true;
                    }
                    (_, Event::Mouse(m)) => {
                        if matches!(m.kind, MouseEventKind::Moved) {
                            if self.in_spectrum_chart(m) {
                                self.mouse_position = Some((m.column, m.row));
                            } else {
                                self.mouse_position = None;
                            }
                        } else {
                            self.mouse_position = None;
                        }
                        self.ui.needs_render = true;
                    }
                    (_, Event::Resize(_, _)) => {
                        self.ui.needs_render = true;
                    }
                    _ => (),
                }
            }

            // render only if something changed
            if self.ui.needs_render {
                terminal.draw(|f| self.draw(f))?;
            }
        }
    }

    fn analyze_microphone_input(&mut self) {
        let (pos, sample_rate, channels);

        match self.settings.mode {
            Mode::Microphone => {
                pos = self
                    .microphone_ringbuffer
                    .copy_latest(&mut self.last_captured_samples_from_ring_buffer);
                sample_rate = self.device_analyzer.sample_rate();
                channels = self.device_data.channels;
            }
            Mode::System => {
                pos = self
                    .system_sound_ringbuffer
                    .copy_latest(&mut self.last_captured_samples_from_ring_buffer);
                // dbg!(&self.last_captured_samples_from_ring_buffer);
                sample_rate = self.system_sound_analyzer.sample_rate();
                channels = self.system_device_data.channels;
            }
            Mode::Player => unreachable!(),
        }

        let sample_rate = sample_rate as usize;

        let (mid_samples, side_samples) = if channels == 2 {
            analyzer::get_mid_and_side_samples(&self.last_captured_samples_from_ring_buffer)
        } else {
            // mono input: the signal itself is the mid channel, side is silence
            (
                self.last_captured_samples_from_ring_buffer.clone(),
                vec![0.; self.last_captured_samples_from_ring_buffer.len()],
            )
        };

        // the mid/side buffers end at the most recent sample, so anchor the
        // FFT window at their end. The window size adapts to the sample rate
        // (~370 ms, capped at 16384 samples).
        let right_bound = mid_samples.len();
        let left_bound = right_bound.saturating_sub(analyzer::fft_window_size(sample_rate as u32));

        // get spectrum
        let mid_spectrum = self
            .mode_analyzer()
            .get_spectrum(&mid_samples[left_bound..right_bound]);
        self.spectrum.mid_freq = match mid_spectrum {
            Ok(spectrum) => spectrum,
            Err(err) => {
                self.handle_error(format!("Error getting frequencies: {err}"));
                vec![(0., 0.)]
            }
        };
        let side_spectrum = self
            .mode_analyzer()
            .get_spectrum(&side_samples[left_bound..right_bound]);
        self.spectrum.side_freq = match side_spectrum {
            Ok(spectrum) => spectrum,
            Err(err) => {
                self.handle_error(format!("Error getting frequencies: {err}"));
                vec![(0., 0.)]
            }
        };

        // get waveform of the last `window` seconds.
        let available = pos.min(self.last_captured_samples_from_ring_buffer.len());
        let waveform_left_bound =
            available.saturating_sub(self.waveform.window * sample_rate * channels as usize);

        let w = &self.last_captured_samples_from_ring_buffer[waveform_left_bound..available];
        Analyzer::get_waveform(w, &mut self.waveform.waveform, pos - w.len());

        // get lufs
        for i in 0..self.lufs.0.len() - 1 {
            self.lufs.0[i] = self.lufs.0[i + 1];
        }

        let current_ring_buffer_pos = match self.settings.mode {
            Mode::Microphone => self.microphone_ringbuffer.get_pos(),
            Mode::System => self.system_sound_ringbuffer.get_pos(),
            Mode::Player => unreachable!(),
        };
        let (analyzer, samples) = match self.settings.mode {
            Mode::Microphone => (
                &mut self.device_analyzer,
                &self.last_captured_samples_from_ring_buffer,
            ),
            Mode::System => (
                &mut self.system_sound_analyzer,
                &self.last_captured_samples_from_ring_buffer,
            ),
            Mode::Player => unreachable!(),
        };
        let len = samples.len() - 1;
        let count = current_ring_buffer_pos.saturating_sub(analyzer.last_analyzed_sample) % len;

        let _ = analyzer.add_samples(&samples[len - count..len]);
        analyzer.last_analyzed_sample = current_ring_buffer_pos;
        let shortterm_lufs = self.mode_analyzer_mut().get_shortterm_lufs();
        self.lufs.0[299] = match shortterm_lufs {
            Ok(lufs) => lufs,
            Err(err) => {
                self.handle_error(format!("Error getting short-term LUFS: {err}"));
                0.0
            }
        };
    }

    fn mode_analyzer(&self) -> &Analyzer {
        match self.settings.mode {
            Mode::Microphone => &self.device_analyzer,
            Mode::System => &self.system_sound_analyzer,
            Mode::Player => &self.file_analyzer,
        }
    }

    fn mode_analyzer_mut(&mut self) -> &mut Analyzer {
        match self.settings.mode {
            Mode::Microphone => &mut self.device_analyzer,
            Mode::System => &mut self.system_sound_analyzer,
            Mode::Player => &mut self.file_analyzer,
        }
    }

    /// Drains `playback_position_rx` and returns the most recent position, or
    /// `None` if no new position arrived since the last call.
    fn drain_playback_position(&mut self) -> Option<usize> {
        let mut latest = None;
        while let Ok(pos) = self.playback_position_rx.try_recv() {
            latest = Some(pos);
        }
        latest
    }

    // had to factor it out so we can update waveform while resizing the window while at pause.
    fn update_waveform_data(&mut self, raw_pos: usize) {
        let Some(audio_file) = self.audio_file.as_ref() else {
            return;
        };

        // built lazily; reset in `receive_audio_file`
        if self.waveform_envelope.is_none() {
            self.waveform_envelope = Some(WaveformEnvelope::new(&audio_file.data.samples));
        }

        let pos = raw_pos / audio_file.channels() as usize;
        self.waveform.playhead = pos;

        let pos_in_sec = pos as f32 / audio_file.sample_rate() as f32;

        enum Pos {
            AtBeginning,
            AtEnd,
            InMiddle,
        }
        let relative_position = if pos_in_sec <= (self.waveform.window as f32 / 2.) {
            Pos::AtBeginning
        } else if pos_in_sec * 1000.
            >= (audio_file.data.duration.as_millis() - (self.waveform.window * 1000 / 2) as u128)
                as f32
        {
            Pos::AtEnd
        } else {
            Pos::InMiddle
        };

        let win = self.waveform.window
            * audio_file.sample_rate() as usize
            * audio_file.channels() as usize;
        let all_samples = &audio_file.data.samples;
        let len = all_samples.len();
        // the absolute sample range to display, clamped to the file
        let (start, end) = match relative_position {
            Pos::AtBeginning => (0, win.min(len)),
            Pos::AtEnd => (len.saturating_sub(win), len),
            Pos::InMiddle => {
                let half = win / 2;
                let start = raw_pos.saturating_sub(half);
                (start, (start + win).min(len))
            }
        };

        // serve the window from the envelope when the bins are wide enough
        // to span whole blocks, otherwise scan the samples directly
        let bins = self.waveform.waveform.len() / 2;
        if bins > 0
            && let Some(envelope) = self.waveform_envelope.as_ref()
            && WaveformEnvelope::suits(win / bins)
        {
            envelope.fill_bins(&mut self.waveform.waveform, start, end);
        } else {
            Analyzer::get_waveform(&all_samples[start..end], &mut self.waveform.waveform, start);
        }
    }

    fn refresh_waveform(&mut self) {
        let channels = self
            .audio_file
            .as_ref()
            .map_or(1, |file| file.channels() as usize);
        let pos = self.waveform.playhead * channels;
        self.update_waveform_data(pos);
    }

    fn refill_blanked_waveform(&mut self) {
        if !self.waveform.needs_refill {
            return;
        }
        self.waveform.needs_refill = false;
        if matches!(self.settings.mode, Mode::Player) && self.audio_file.is_some() {
            self.refresh_waveform();
            self.ui.needs_render = true;
        }
    }

    fn analyze_audio_file_samples(&mut self, raw_pos: usize) {
        self.update_waveform_data(raw_pos);

        // we must divide the position by number of channels
        let audio_file = self
            .audio_file
            .as_ref()
            .expect("guarded by is_some() in run()");
        let pos = self.waveform.playhead;

        // get spectrum
        let spectrum_left_bound =
            pos.saturating_sub(analyzer::fft_window_size(audio_file.sample_rate()));
        if spectrum_left_bound != 0 {
            let mid_samples_len = audio_file.data.mid_samples.len();
            let side_samples_len = audio_file.data.side_samples.len();

            // check bounds to prevent panic when file was changed
            let mid_samples = if pos <= mid_samples_len && spectrum_left_bound < mid_samples_len {
                &audio_file.data.mid_samples[spectrum_left_bound..pos]
            } else {
                &[]
            };
            let side_samples = if pos <= side_samples_len && spectrum_left_bound < side_samples_len
            {
                &audio_file.data.side_samples[spectrum_left_bound..pos]
            } else {
                &[]
            };

            self.spectrum.mid_freq = match self.file_analyzer.get_spectrum(mid_samples) {
                Ok(spectrum) => spectrum,
                Err(_err) => {
                    // can't log the error because this fn takes a mutable reference
                    // but we already have 2 shared references.
                    // but it doesn't really matter(?), this message is mostly for microphone input
                    // self.handle_error(format!("Error getting frequencies: {}. Perhaps your microphone's sample rate is too low.", err));
                    vec![(0., 0.)]
                }
            };
            self.spectrum.side_freq = match self.file_analyzer.get_spectrum(side_samples) {
                Ok(spectrum) => spectrum,
                Err(_err) => {
                    // can't log the error because this fn takes a mutable reference
                    // but we already have 2 shared references.
                    // but it doesn't really matter(?), this message is mostly for microphone input
                    // self.handle_error(format!("Error getting frequencies: {}. Perhaps your microphone's sample rate is too low.", err));
                    vec![(0., 0.)]
                }
            };
        }

        // get lufs lufs uses all channels (update every frame for accuracy)
        let lufs_left_bound = raw_pos.saturating_sub(16384);
        if lufs_left_bound != 0 {
            for i in 0..self.lufs.0.len() - 1 {
                self.lufs.0[i] = self.lufs.0[i + 1];
            }
            let samples_len = audio_file.data.samples.len();
            // check bounds to prevent panic when file was changed
            if raw_pos <= samples_len && lufs_left_bound < samples_len {
                if let Err(err) = self
                    .file_analyzer
                    .add_samples(&audio_file.data.samples[lufs_left_bound..raw_pos])
                {
                    self.handle_error(format!("Could not get samples for LUFS analyzer: {err}"));
                }
                self.lufs.0[299] = match self.file_analyzer.get_shortterm_lufs() {
                    Ok(lufs) => lufs,
                    Err(err) => {
                        self.handle_error(format!("Error getting short-term LUFS: {err}"));
                        0.0
                    }
                };
            }
        }
    }

    fn handle_input(&mut self, key: &KeyEvent) {
        match key.code {
            KeyCode::Char('e') => {
                self.explorer.set_cwd(&self.current_directory).unwrap();
                self.ui.popup_state = PopupState::InExplorer;
            }
            // show side spectrum
            KeyCode::Char('S') => self.spectrum.show_side_freq = !self.spectrum.show_side_freq,
            // show mid spectrum
            KeyCode::Char('M') => self.spectrum.show_mid_freq = !self.spectrum.show_mid_freq,
            // pause/play
            KeyCode::Char(' ') => {
                match self.settings.mode {
                    Mode::Player => {
                        if let Err(_err) = self.player_command_tx.send(PlayerCommand::ChangeState) {
                            //TODO: log sending error
                        }
                        self.is_playing_audio = !self.is_playing_audio;
                        // do this so lufs update only on play, not pause
                        if self.is_playing_audio {
                            self.lufs.0 = [-100.; 300];
                            self.file_analyzer.reset();
                        }
                    }
                    Mode::Microphone => {
                        self.lufs.0 = [-100.; 300];
                        self.device_analyzer
                            .create_loudness_meter(
                                self.device_data.channels as u32,
                                self.device_analyzer.sample_rate(),
                            )
                            .unwrap();
                    }
                    Mode::System => {
                        self.lufs.0 = [-100.; 300];
                        self.system_sound_analyzer
                            .create_loudness_meter(
                                self.system_device_data.channels as u32,
                                self.system_sound_analyzer.sample_rate(),
                            )
                            .unwrap();
                    }
                }
            }
            // move playhead right and left
            KeyCode::Right if matches!(self.settings.mode, Mode::Player) => {
                self.waveform.timer.right_arrow = Some(Instant::now());
                self.lufs.0 = [-100.; 300];
                self.file_analyzer.reset();
                if let Err(_err) = self.player_command_tx.send(PlayerCommand::MoveRight) {
                    //TODO: log sending error
                }
            }
            KeyCode::Left if matches!(self.settings.mode, Mode::Player) => {
                self.waveform.timer.left_arrow = Some(Instant::now());
                self.lufs.0 = [-100.; 300];
                self.file_analyzer.reset();
                if let Err(_err) = self.player_command_tx.send(PlayerCommand::MoveLeft) {
                    //TODO: log sending error
                }
            }
            KeyCode::Char('1') => self.ui.show_window.toggle(ShowWindow::WAVEFORM),
            KeyCode::Char('2') => self.ui.show_window.toggle(ShowWindow::SPECTRUM),
            KeyCode::Char('3') => self.ui.show_window.toggle(ShowWindow::LOUDNESS),
            // this sends a test error
            // only in debug mode
            #[cfg(debug_assertions)]
            KeyCode::Char('y') => self
                .player_command_tx
                .send(PlayerCommand::ShowTestError)
                .unwrap(),
            // show devices
            KeyCode::Char('d') if matches!(self.settings.mode, Mode::Microphone) => {
                self.ui.popup_state = PopupState::InDeviceList;
            }
            // change mode
            KeyCode::Char('m') => {
                let new_mode = match self.settings.mode {
                    Mode::Player => Mode::Microphone,
                    #[cfg(target_os = "macos")]
                    Mode::Microphone => {
                        system_sound_capture::ensure_screen_capture_permission();
                        Mode::System
                    }
                    #[cfg(not(target_os = "macos"))]
                    Mode::Microphone => Mode::Player,
                    Mode::System => Mode::Player,
                };
                self.reset_charts();
                self.set_mode(new_mode);
            }
            KeyCode::Char('t') => self.ui.popup_state = PopupState::InThemesList,
            KeyCode::Char('=' | '+') => {
                let d = if matches!(key.code, KeyCode::Char('+')) {
                    5
                } else {
                    1
                };
                self.waveform.timer.plus_sign = Some(Instant::now());
                self.waveform.window = self.waveform.window.saturating_sub(d).max(1);
                if matches!(self.settings.mode, Mode::Player) {
                    self.refresh_waveform();
                }
                self.ui.needs_render = true;
            }
            KeyCode::Char('-' | '_') => {
                let d = if matches!(key.code, KeyCode::Char('_')) {
                    5
                } else {
                    1
                };
                let bound = match self.settings.mode {
                    Mode::Player => self
                        .audio_file
                        .as_ref()
                        .map_or(15, |file| file.data.duration.as_secs()),
                    _ => 15,
                };
                self.waveform.timer.minus_sign = Some(Instant::now());
                self.waveform.window = usize::min(self.waveform.window + d, bound.max(1) as usize);
                if matches!(self.settings.mode, Mode::Player) {
                    self.refresh_waveform();
                }
                self.ui.needs_render = true;
            }
            KeyCode::Char('h' | '?') | KeyCode::F(1) => {
                self.ui.popup_state = PopupState::InHelpMessage;
            }
            KeyCode::Char('i') => self.ui.popup_state = PopupState::InInfo,
            KeyCode::Char('z') => self.settings.zen = !self.settings.zen,
            KeyCode::Char('s') => self.ui.popup_state = PopupState::InSettings,
            _ => (),
        }
    }

    fn handle_explorer_input(&mut self, key: &KeyEvent) {
        match key.code {
            KeyCode::Char('q' | 'e') => self.ui.popup_state = PopupState::None,
            KeyCode::Enter => {
                let file = self.explorer.current();
                let file_path = self.explorer.current().path.clone();
                if file.is_file() {
                    if file_path.extension().unwrap() == "theme"
                        || file_path.extension().unwrap() == "toml"
                    {
                        self.apply_theme_file(&file_path);
                    } else {
                        self.select_audio_file(file_path);
                    }
                }
            }
            _ => (),
        }
    }

    fn handle_themes_list_input(&mut self, key: &KeyEvent) {
        match key.code {
            // Quick selection with numbers 0-9 when themes list is open
            KeyCode::Char('q' | 't') => self.ui.popup_state = PopupState::None,
            KeyCode::Char(c) if c.is_ascii_digit() => {
                let index = (c as usize) - ('0' as usize);
                self.select_theme(index);
            }
            // Arrow key navigation for device and theme list
            KeyCode::Up => {
                let total = list_themes().len() + 2; // + 1 for default and + 1 for custom theme
                let current = self.ui.selected_theme.selected().unwrap_or(0);
                self.ui
                    .selected_theme
                    .select(Some(wrap_index(current, -1, total)));
            }
            KeyCode::Down => {
                let total = list_themes().len() + 2; // + 1 for default and + 1 for custom theme
                let current = self.ui.selected_theme.selected().unwrap_or(0);
                self.ui
                    .selected_theme
                    .select(Some(wrap_index(current, 1, total)));
            }
            KeyCode::Enter => {
                self.select_theme(self.ui.selected_theme.selected().unwrap_or(0));
            }
            _ => (),
        }
    }

    fn handle_device_list_input(&mut self, key: &KeyEvent) {
        match key.code {
            // Select device using its index if the device list is shown
            KeyCode::Char('q' | 'd') => self.ui.popup_state = PopupState::None,
            KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                let index = (c as usize) - ('0' as usize);
                if let Err(err) = self.select_device(index) {
                    self.handle_error(format!("Failed to select device: {err}"));
                }
                self.settings.selected_device_index = Some(index);
            }
            KeyCode::Up => {
                let total = list_input_devices().len();
                let current = self.ui.selected_device.selected().unwrap_or(0);
                self.ui
                    .selected_device
                    .select(Some(wrap_index(current, -1, total)));
            }
            KeyCode::Down => {
                let total = list_input_devices().len();
                let current = self.ui.selected_device.selected().unwrap_or(0);
                self.ui
                    .selected_device
                    .select(Some(wrap_index(current, 1, total)));
            }
            KeyCode::Enter => {
                if let Err(err) =
                    self.select_device(self.ui.selected_device.selected().unwrap_or(0))
                {
                    self.handle_error(format!("Failed to select device: {err}"));
                }
            }
            _ => (),
        }
    }

    fn handle_settings_input(&mut self, key: &KeyEvent) {
        let total = 2; // gotta remember how many settings options we have lol
        let current = self.ui.selected_setting.selected().unwrap_or(0);
        let editing = match current {
            // TODO: enum or something that represents different options so i don't have to remember.
            // but there's only 2 of them right now so it's ok
            0 => &mut self.settings.spectrum_upper_bound,
            1 => &mut self.settings.spectrum_lower_bound,
            _ => &mut self.settings.spectrum_upper_bound,
        };
        match key.code {
            // Select device using its index if the device list is shown
            KeyCode::Char('q' | 's') => self.ui.popup_state = PopupState::None,
            KeyCode::Up => self
                .ui
                .selected_setting
                .select(Some(wrap_index(current, -1, total))),

            KeyCode::Down => self
                .ui
                .selected_setting
                .select(Some(wrap_index(current, 1, total))),
            KeyCode::Right => *editing += 1.,
            KeyCode::Left => *editing -= 1.,
            KeyCode::Char(' ') => match current {
                // TODO: enum or something that represents different options so i don't have to remember.
                // but there's only 2 of them right now so it's ok
                0 => self.settings.spectrum_upper_bound = -18.,
                1 => self.settings.spectrum_lower_bound = -100.,
                _ => self.settings.spectrum_upper_bound = -18.,
            },
            _ => (),
        }
    }

    /// Save UI state
    fn save_state(&mut self) {
        if let Some(mut config_path) = config_dir() {
            config_path.push("soundscope");
            if let Err(err) = fs::create_dir_all(&config_path) {
                self.handle_error(format!("Error saving state: {err}"));
                return;
            }

            let mode_str = match self.settings.mode {
                Mode::Player => "player",
                Mode::Microphone => "microphone",
                Mode::System => "system",
            };

            let state_file = config_path.join("state");
            let contents = format!(
                r#"waveform={}
spectrum={}
loudness={}
zen={}
mode={}
spectrum_upper_bound={}
spectrum_lower_bound={}
release_notes_version={}
"#,
                self.ui.show_window.contains(ShowWindow::WAVEFORM),
                self.ui.show_window.contains(ShowWindow::SPECTRUM),
                self.ui.show_window.contains(ShowWindow::LOUDNESS),
                self.settings.zen,
                mode_str,
                self.settings.spectrum_upper_bound,
                self.settings.spectrum_lower_bound,
                self.settings
                    .release_notes_seen_version
                    .as_deref()
                    .unwrap_or(""),
            );

            if let Err(err) = fs::write(&state_file, contents) {
                self.handle_error(format!("Error saving state: {err}"));
            }
        }
    }

    fn select_device(&mut self, index: usize) -> Result<()> {
        let devices = list_input_devices();
        if index > devices.len() - 1 {
            return Err(eyre!("Invalid device index: {}", index + 1));
        }

        if let Some(stream) = &self.microphone_capture_stream {
            stream.pause().unwrap();
            self.microphone_capture_stream = None;
        }
        let device = devices[index].1.clone();
        let audio_device = AudioDevice::new(Some(device));

        self.waveform.device_name.clone_from(&devices[index].0);
        let sr = audio_device.config().sample_rate.0;
        let channels = audio_device.config().channels;

        self.device_data.channels = channels;

        let capacity = (sr * 15 * channels as u32).next_power_of_two() as usize;
        let rbuffer = RingBuffer::with_capacity(capacity);
        self.microphone_ringbuffer = Arc::new(rbuffer);
        self.last_captured_samples_from_ring_buffer = vec![0.; capacity];

        let stream = match audio_capture::build_input_stream(
            self.microphone_ringbuffer.clone(),
            &audio_device,
        ) {
            Ok(stream) => stream,
            Err(err) => {
                return Err(eyre!("Failed to create audio capture stream: {}", err));
            }
        };
        self.microphone_capture_stream = Some(stream);
        self.microphone_capture_stream.as_ref().unwrap().play()?;
        self.ui.popup_state = PopupState::None;
        if let Err(err) = self
            .device_analyzer
            .create_loudness_meter(channels as u32, sr)
        {
            self.handle_error(format!("Could not create an analyzer for a device: {err}"));
        }

        self.spectrum.gain_compensation = 0.0;
        Ok(())
    }

    // TODO: code is almost identical to the previous function. Maybe factor it out?
    fn connect_system_tap_device(&mut self) -> Result<()> {
        let devices = list_input_devices();
        let device = devices[0].1.clone();
        let audio_device = AudioDevice::new(Some(device));

        let sr = audio_device.config().sample_rate.0;
        let channels = audio_device.config().channels;

        self.system_device_data.channels = channels;

        let capacity = (sr * 15 * channels as u32).next_power_of_two() as usize;
        let rbuffer = RingBuffer::with_capacity(capacity);
        self.system_sound_ringbuffer = Arc::new(rbuffer);
        self.last_captured_samples_from_ring_buffer = vec![0.; capacity];

        let stream = match audio_capture::build_input_stream(
            self.system_sound_ringbuffer.clone(),
            &audio_device,
        ) {
            Ok(stream) => stream,
            Err(err) => {
                return Err(eyre!("Failed to create audio capture stream: {}", err));
            }
        };
        self.system_sound_capture_stream = Some(stream);
        self.system_sound_capture_stream.as_ref().unwrap().play()?;
        if let Err(err) = self
            .system_sound_analyzer
            .create_loudness_meter(channels as u32, sr)
        {
            self.handle_error(format!(
                "Could not create an analyzer for a system sound capture device: {err}"
            ));
        }

        self.spectrum.gain_compensation = 0.0;
        Ok(())
    }

    fn select_theme(&mut self, index: usize) {
        let themes = builtin_themes::list_themes();

        // Check if index is for "Default Theme" (first option, index 0)
        if index == 0 {
            let mut theme = Theme::default();
            theme.apply_global_as_default();
            self.set_theme(theme);

            // Save theme choice to current_theme file
            if let Some(mut config_path) = config_dir() {
                config_path.push("soundscope");
                if let Err(err) = fs::create_dir_all(&config_path) {
                    self.handle_error(format!(
                        "Error saving a theme. Make sure ~/.config/soundscope exists: {err}"
                    ));
                    return;
                }
                let current_theme_file = config_path.join("current_theme");
                if let Err(err) = fs::write(&current_theme_file, "DEFAULT") {
                    self.handle_error(format!("Error saving theme choice: {err}"));
                }
            }

            self.ui.popup_state = PopupState::None;
            return;
        }

        // Check if index is for "Custom Theme" (last option)
        if index == themes.len() + 1 {
            // Open explorer for custom theme selection
            if let Some(config_path) = config_dir() {
                if !config_path.join("soundscope").exists() {
                    self.handle_error(
                        "Config directory not found. Create ~/.config/soundscope and place {name}.toml files in it to use custom themes.".to_owned(),
                    );
                    return;
                }
                self.explorer
                    .set_cwd(config_path.join("soundscope"))
                    .unwrap();
                self.ui.popup_state = PopupState::InExplorer;
            }
            return;
        }

        // Get theme name and load it (index - 1 because 0 is default)
        let theme_name = themes[index - 1];
        if let Some(theme) = builtin_themes::get_by_name(theme_name) {
            self.set_theme(theme);

            // Save theme choice to current_theme file
            if let Some(mut config_path) = config_dir() {
                config_path.push("soundscope");
                if let Err(err) = fs::create_dir_all(&config_path) {
                    self.handle_error(format!(
                        "Error saving a theme. Make sure ~/.config/soundscope exists: {err}"
                    ));
                    return;
                }
                let current_theme_file = config_path.join("current_theme");
                if !current_theme_file.exists()
                    && let Err(err) = File::create(&current_theme_file)
                {
                    self.handle_error(format!(
                        "Error saving a theme. Make sure ~/.config/soundscope exists: {err}"
                    ));
                    return;
                }
                // Save as "builtin:theme_name" format
                let theme_identifier = format!("builtin:{theme_name}");
                if let Err(err) = fs::write(&current_theme_file, &theme_identifier) {
                    self.handle_error(format!("Error saving theme choice: {err}"));
                }
            }

            self.ui.popup_state = PopupState::None;
        }
    }

    fn handle_error(&mut self, message: String) {
        self.ui.error_text = message;
        self.ui.error_timer = Some(Instant::now());
    }

    fn select_audio_file(&mut self, file_path: PathBuf) {
        // reset everything
        self.reset_charts();
        self.ui.popup_state = PopupState::None;

        if let Err(_err) = self
            .player_command_tx
            .send(PlayerCommand::SelectFile(file_path))
        {
            //TODO: log sending error
        }

        // blocking receiver
        if let Ok(audio_file) = self.audio_file_rx.recv() {
            self.receive_audio_file(audio_file);
        }
        self.ui.needs_render = true;
    }

    fn apply_theme_file(&mut self, file_path: &PathBuf) {
        let mut theme = self.load_theme(file_path).unwrap_or_default();
        theme.apply_global_as_default();
        self.set_theme(theme);
    }

    fn get_popup_area_with_percentage(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
        let vertical = Layout::vertical([Constraint::Percentage(percent_y)]).flex(Flex::Center);
        let horizontal = Layout::horizontal([Constraint::Percentage(percent_x)]).flex(Flex::Center);
        let [area] = vertical.areas(area);
        let [area] = horizontal.areas(area);
        area
    }

    fn get_popup_area_with_lenght(area: Rect, length_x: u16, length_y: u16) -> Rect {
        let vertical = Layout::vertical([Constraint::Length(length_x)]).flex(Flex::Center);
        let horizontal = Layout::horizontal([Constraint::Length(length_y)]).flex(Flex::Center);
        let [area] = vertical.areas(area);
        let [area] = horizontal.areas(area);
        area
    }

    fn get_error_popup_area(area: Rect) -> Rect {
        let vertical = Layout::vertical(Constraint::from_ratios([(5, 6), (1, 6)]));
        let horizontal = Layout::horizontal(Constraint::from_ratios([(1, 6), (5, 6)]));
        let [_, area] = vertical.areas(area);
        let [area, _] = horizontal.areas(area);
        area
    }

    fn render_error_message(&mut self, f: &mut Frame) {
        let s = Style::default().bg(self.ui.theme.error.background.unwrap());
        let bd = s.fg(self.ui.theme.error.borders.unwrap());
        let fg = s.fg(self.ui.theme.error.foreground.unwrap());
        let message = self.ui.error_text.clone();

        // render only if timer is active (cleanup happens in main loop)
        if self.ui.error_timer.is_none() {
            return;
        }

        let error_popup_area = Self::get_error_popup_area(f.area());
        f.render_widget(Clear, error_popup_area);
        f.render_widget(
            Paragraph::new(message.to_line().style(fg))
                .block(Block::bordered().border_type(BorderType::Rounded).style(bd))
                .wrap(Wrap { trim: true }),
            error_popup_area,
        );
    }

    fn render_help_message(&self, f: &mut Frame) {
        let s = Style::default()
            .fg(self.ui.theme.help.foreground.unwrap())
            .bg(self.ui.theme.help.background.unwrap());
        let bd = s.fg(self.ui.theme.help.borders.unwrap());
        let hl = s.fg(self.ui.theme.help.highlight.unwrap());

        let rows = vec![
            table_row!["1", "Toggle waveform", hl],
            table_row!["2", "Toggle spectrum", hl],
            table_row!["3", "Toggle loudness", hl],
            table_row!["e", "Toggle explorer", hl],
            table_row!["m", "Change mode", hl],
            table_row!["d", "Toggle device list", hl],
            table_row!["t", "Select theme", hl],
            table_row!["s", "Open settings", hl],
            table_row!["z", "Toggle zen mode", hl],
            table_row!["?/h/F1", "Show this window", hl],
            table_row!["q/Ctrl+c", "Quit", hl],
            table_row!["q/Escape", "Close pop-up window", hl],
            table_row!["M", "Toggle mid frequencies", hl],
            table_row!["S", "Toggle side frequencies", hl],
            table_row!["Right", "Jump forward 5s", hl],
            table_row!["Left", "Jump back 5s", hl],
            table_row!["Space", "Play/Pause (Player)", hl],
            table_row!["Space", "Reset loudness meter", hl],
            table_row!["", "(Microphone & System)", hl],
            table_row!["-/_", "Zoom waveform in", hl],
            table_row!["=/+", "Zoom waveform out", hl],
            table_row!["1-9", "Select device/theme", hl],
            table_row!["Up/Down", "Navigate in explorer", hl],
            table_row!["", "device and theme lists", hl],
        ];
        let area = Self::get_popup_area_with_lenght(f.area(), (rows.len() + 2) as u16, 39);
        f.render_widget(Clear, area);

        let widths = [Constraint::Percentage(30), Constraint::Percentage(70)];
        let table = Table::new(rows, widths).style(s).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title("Help")
                .style(bd),
        );

        f.render_widget(table, area);
    }

    fn render_info(&self, f: &mut Frame) {
        let s = Style::default()
            .fg(self.ui.theme.info.foreground.unwrap())
            .bg(self.ui.theme.info.background.unwrap());
        let bd = s.fg(self.ui.theme.info.borders.unwrap());
        let hl = s.fg(self.ui.theme.info.highlight.unwrap());

        let (field_name, name, sample_rate, channels) = match self.settings.mode {
            Mode::Microphone => {
                let name = self.waveform.device_name.clone();
                if name.is_empty() {
                    (
                        "Device:",
                        "---".to_owned(),
                        "---".to_owned(),
                        "---".to_owned(),
                    )
                } else {
                    (
                        "Device:",
                        name,
                        self.device_analyzer.sample_rate().to_string(),
                        self.device_data.channels.to_string(),
                    )
                }
            }
            Mode::System => (
                "Device:",
                SYSTEM_TAP_DEVICE_NAME.to_owned(),
                self.system_sound_analyzer.sample_rate().to_string(),
                self.system_device_data.channels.to_string(),
            ),
            Mode::Player => match self.audio_file {
                Some(ref f) => (
                    "Name:",
                    f.data.title.clone(),
                    self.system_sound_analyzer.sample_rate().to_string(),
                    self.system_device_data.channels.to_string(),
                ),
                None => (
                    "Name:",
                    "---".to_owned(),
                    "---".to_owned(),
                    "---".to_owned(),
                ),
            },
        };
        let duration_str = if let Some(ref f) = self.audio_file {
            fmt_time(f.data.duration.as_secs())
        } else {
            "---".to_owned()
        };

        let field_width = "Sample rate:".len() as u16;
        let value_width = (name.len() as u16).max(15);
        let height = if matches!(self.settings.mode, Mode::Player) {
            6
        } else {
            5
        };
        let area =
            Self::get_popup_area_with_lenght(f.area(), height, value_width + field_width + 3);
        f.render_widget(Clear, area);
        let mut rows = vec![
            table_row![field_name, name, hl, left_aligned, into_left_aligned_line],
            table_row![
                "Channels:",
                channels,
                hl,
                left_aligned,
                into_left_aligned_line
            ],
            table_row![
                "Sample rate:",
                sample_rate,
                hl,
                left_aligned,
                into_left_aligned_line
            ],
        ];
        if matches!(self.settings.mode, Mode::Player) {
            rows.push(table_row![
                "Duration:",
                duration_str,
                hl,
                left_aligned,
                into_left_aligned_line
            ]);
        }
        let widths = [
            Constraint::Length(field_width),
            Constraint::Length(value_width),
        ];
        let table = Table::new(rows, widths).style(s).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title("Info")
                .style(bd),
        );

        f.render_widget(table, area);
    }

    fn render_settings(&mut self, f: &mut Frame) {
        let s = Style::default()
            .fg(self.ui.theme.settings.foreground.unwrap())
            .bg(self.ui.theme.settings.background.unwrap());
        let bd = s.fg(self.ui.theme.settings.borders.unwrap());
        let hl = s.fg(self.ui.theme.settings.highlight.unwrap());

        fn make_a_row<'a>(setting: &'a str, value: &'a str, hl: Option<Style>) -> Row<'a> {
            if let Some(hl) = hl {
                return Row::new(vec![
                    Cell::new(setting.set_style(hl)),
                    Cell::new(value).set_style(hl),
                ]);
            }
            Row::new(vec![Cell::new(setting), Cell::new(value)])
        }

        fn h(this: usize, selected: usize, hl: Style) -> Option<Style> {
            if selected == this { Some(hl) } else { None }
        }

        let sel = self.ui.selected_setting.selected().unwrap_or_default();

        let spub = format!("← {} →", self.settings.spectrum_upper_bound);
        let splb = format!("← {} →", self.settings.spectrum_lower_bound);

        let rows = vec![
            make_a_row("Spectrogram upper bound", &spub, h(0, sel, hl)),
            make_a_row("Spectrogram lower bound", &splb, h(1, sel, hl)),
        ];
        let area = Self::get_popup_area_with_lenght(f.area(), (rows.len() + 2) as u16, 40);
        f.render_widget(Clear, area);

        let widths = [Constraint::Percentage(70), Constraint::Percentage(30)];
        let table = Table::new(rows, widths).style(s).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                // .title("Settings")
                .title("← & → to change; space to default")
                .style(bd),
        );

        f.render_widget(table, area);
    }

    fn show_release_notes(&mut self, f: &mut Frame) {
        // what is this auto-formatting? (╥‸╥)
        let s = Style::default().fg(self.ui.theme.global.foreground).bg(self
            .ui
            .theme
            .global
            .background);
        let hl = s.fg(self.ui.theme.global.highlight.unwrap());
        let notes = "\n".to_owned() + include_str!("release_notes.txt") + "\n";

        // I just manually set width and height for each release note
        let area = Self::get_popup_area_with_lenght(f.area(), 14 + 2, 49 + 2); // +2 for borders
        f.render_widget(Clear, area);

        let title = format!("Release notes ({})", env!("CARGO_PKG_VERSION"));
        let paragraph = Paragraph::new(notes).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title(title.to_line().style(hl))
                .title_bottom("Close ".to_span() + "(Esc)".to_span().style(hl))
                .title_bottom(
                    ("Don't show again ".to_span() + "(Enter)".to_span().style(hl)).right_aligned(),
                )
                .style(s),
        );

        f.render_widget(paragraph, area);
    }

    fn reset_charts(&mut self) {
        self.is_playing_audio = false;
        self.waveform.waveform.clear();
        self.waveform.playhead = 0;
        self.spectrum.mid_freq.clear();
        self.spectrum.side_freq.clear();
        self.spectrum.gain_compensation = 0.0;
        self.lufs.0 = [-100.; 300];
    }

    /// Switch the mode; each mode keeps its own waveform window.
    fn set_mode(&mut self, mode: Mode) {
        self.waveform.switch_window(self.settings.mode, mode);
        self.settings.mode = mode;
    }

    fn load_theme(&mut self, path: &PathBuf) -> Option<Theme> {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let current_theme = config_dir().unwrap().join("soundscope/current_theme");
        if let Err(err) = fs::write(&current_theme, &name) {
            self.handle_error(format!("Error saving chosen theme: {err}"));
        }
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(err) => {
                self.handle_error(format!("Error reading {name}: {err}"));
                return None;
            }
        };
        let mut contents = String::new();
        if let Err(err) = file.read_to_string(&mut contents) {
            self.handle_error(format!("Error reading {name}: {err}"));
            return None;
        }
        if contents == "DEFAULT" {
            return None;
        }
        let theme = match toml::from_str(&contents) {
            Ok(theme) => theme,
            Err(err) => {
                if let Err(err) = fs::write(&current_theme, "DEFAULT") {
                    self.handle_error(format!("Error setting theme to DEFAULT: {err}"));
                }
                self.handle_error(format!("Error reading {name}: {err}"));
                return None;
            }
        };
        Some(theme)
    }

    /// Called at startup to apply the current theme from a `current_theme` file if it exists
    fn apply_current_theme(&mut self, path: &Path, current_theme_file: &Path) {
        // read contents of current_theme file
        // this is the name of the theme {name}.toml or "builtin:theme_name"
        match fs::read_to_string(current_theme_file) {
            Ok(theme_file) => {
                if theme_file == "DEFAULT" {
                    let mut theme = Theme::default();
                    theme.apply_global_as_default();
                    self.set_theme(theme);
                } else if theme_file.starts_with("builtin:") {
                    // Load builtin theme
                    let theme_name = theme_file.strip_prefix("builtin:").unwrap();
                    if let Some(theme) = builtin_themes::get_by_name(theme_name) {
                        self.set_theme(theme);
                    } else {
                        self.handle_error(format!(
                            "Builtin theme '{theme_name}' not found. Applying default theme."
                        ));
                        let mut theme = Theme::default();
                        theme.apply_global_as_default();
                        self.set_theme(theme);
                    }
                } else {
                    let theme_file = path.join(&theme_file);
                    let theme = if theme_file.exists() {
                        let mut theme = if let Some(theme) = self.load_theme(&theme_file) {
                            theme
                        } else {
                            self.handle_error(format!(
                                "Error loading theme {}, Applying default",
                                theme_file.display()
                            ));
                            Theme::default()
                        };
                        theme.apply_global_as_default();
                        theme
                    } else {
                        self.handle_error(format!(
                            "Theme file {} not found. Applying default theme.",
                            theme_file.display()
                        ));
                        if let Err(err) = fs::write(current_theme_file, "DEFAULT") {
                            self.handle_error(format!("Error setting theme to DEFAULT: {err}"));
                        }
                        let mut theme = Theme::default();
                        theme.apply_global_as_default();
                        theme
                    };
                    self.set_theme(theme);
                }
            }
            Err(err) => {
                self.handle_error(format!(
                    "Error reading current_theme file {err}. Applying default theme."
                ));
                if let Err(err) = fs::write(current_theme_file, "DEFAULT") {
                    self.handle_error(format!("Error setting theme to DEFAULT: {err}"));
                }
                let mut theme = Theme::default();
                theme.apply_global_as_default();
                self.set_theme(theme);
            }
        }
    }

    fn load_state(&mut self, state_file: &std::path::Path, startup_file_was_provided: bool) {
        let Ok(contents) = fs::read_to_string(state_file) else {
            return;
        };

        for line in contents.lines() {
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let val = val.trim();

            match key.trim() {
                "waveform" => {
                    if let Ok(enabled) = val.parse::<bool>() {
                        self.ui.show_window.set(ShowWindow::WAVEFORM, enabled);
                    }
                }
                "spectrum" => {
                    if let Ok(enabled) = val.parse::<bool>() {
                        self.ui.show_window.set(ShowWindow::SPECTRUM, enabled);
                    }
                }
                "loudness" => {
                    if let Ok(enabled) = val.parse::<bool>() {
                        self.ui.show_window.set(ShowWindow::LOUDNESS, enabled);
                    }
                }
                "zen" => {
                    if let Ok(enabled) = val.parse::<bool>() {
                        self.settings.zen = enabled;
                    }
                }
                "mode" => {
                    let mode = if startup_file_was_provided {
                        Mode::Player
                    } else {
                        match val {
                            "player" => Mode::Player,
                            "microphone" => Mode::Microphone,
                            "system" => Mode::System,
                            _ => continue,
                        }
                    };
                    self.set_mode(mode);
                }
                "spectrum_upper_bound" => {
                    let b = val.parse::<f64>().unwrap_or(-18.);
                    self.settings.spectrum_upper_bound = b;
                }
                "spectrum_lower_bound" => {
                    let b = val.parse::<f64>().unwrap_or(-100.);
                    self.settings.spectrum_lower_bound = b;
                }
                "release_notes_version" => {
                    self.settings.release_notes_seen_version =
                        (!val.is_empty()).then(|| val.to_owned());
                }
                _ => {}
            }
        }
    }

    fn in_spectrum_chart(&self, m: &MouseEvent) -> bool {
        if self.ui.show_window.contains(ShowWindow::SPECTRUM)
            && let Some(r) = self.ui.chart_rect
        {
            let x = m.column;
            let y = m.row;
            let width = r.width;
            let height = r.height;
            // hardcode boundries of the spectrum chart.
            // because it does not occupy the whole rectangle
            let x_min = r.x + 8;
            let y_min = r.y + 1;
            let x_max = r.x + width - 1;
            let y_max = r.y + height - 3;
            return x_min <= x && x < x_max && y_min <= y && y < y_max;
        }
        false
    }

    fn map_mouse_position_to_chart_point(
        x: u16,
        max_x: u16,
        y: u16,
        max_y: u16,
        spectrum_upper_bound: f64,
        spectrum_lower_bound: f64,
    ) -> (f32, f32) {
        // x
        let min_freq_log = 20f32.log10();
        let max_freq_log = 20000f32.log10();
        let log_range = max_freq_log - min_freq_log;

        let t = x as f32 / max_x as f32;
        let log_freq = min_freq_log + t * log_range;
        let x = 10f32.powf(log_freq);

        // y
        let t = y as f32 / max_y as f32;
        let y =
            spectrum_upper_bound as f32 + t * (spectrum_lower_bound - spectrum_upper_bound) as f32;

        (x, y)
    }
}

fn wrap_index(current: usize, delta: isize, len: usize) -> usize {
    (current as isize + delta).rem_euclid(len as isize) as usize
}

fn config_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        // On macOS, use ~/.config instead of ~/Library/Application Support
        let home = std::env::var("HOME").ok()?;
        Some(PathBuf::from(home).join(".config"))
    } else {
        dirs::config_local_dir()
    }
}

#[inline]
fn fmt_time(secs: u64) -> String {
    format!("{:0>2}:{:0>2}", secs / 60, secs % 60)
}

/// pub run function that initializes the terminal and runs the application
pub fn run(
    audio_file: Option<AudioFile>,
    player_command_tx: Sender<PlayerCommand>,
    audio_file_rx: Receiver<AudioFile>,
    playback_position_rx: Receiver<usize>,
    error_rx: Receiver<String>,
    startup_file: Option<PathBuf>,
) -> Result<()> {
    let terminal = ratatui::init();
    ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::EnableMouseCapture
    )?;

    let app_result = App::new(
        audio_file,
        player_command_tx,
        audio_file_rx,
        playback_position_rx,
        error_rx,
    )?
    .run(terminal, startup_file);
    ratatui::restore();
    app_result
}

#[cfg(test)]
mod tests {

    use super::*;
    use crossbeam::channel;

    fn create_test_app() -> App {
        let (player_command_tx, _) = channel::unbounded();
        let (_, audio_file_rx) = channel::unbounded();
        let (_, playback_position_rx) = channel::unbounded();
        let (_, error_rx) = channel::unbounded();

        App::new(
            None,
            player_command_tx,
            audio_file_rx,
            playback_position_rx,
            error_rx,
        )
        .unwrap()
    }

    /// Simulates selecting a microphone: sets up the mode, analyzer, ring
    /// buffer and snapshot buffer the same way `select_device` does, but
    /// without a real input device.
    fn connect_test_microphone(app: &mut App, channels: u16, sample_rate: u32) {
        app.settings.mode = Mode::Microphone;
        app.device_data.channels = channels;
        app.device_analyzer
            .create_loudness_meter(channels as u32, sample_rate)
            .unwrap();

        let capacity = (sample_rate as usize * 15 * channels as usize).next_power_of_two();
        app.microphone_ringbuffer = Arc::new(RingBuffer::with_capacity(capacity));
        app.last_captured_samples_from_ring_buffer = vec![0.; capacity];
    }

    /// Same as [`connect_test_microphone`], but for system sound capture
    /// (mirrors `connect_system_tap_device`).
    fn connect_test_system_sound(app: &mut App, channels: u16, sample_rate: u32) {
        app.settings.mode = Mode::System;
        app.system_device_data.channels = channels;
        app.system_sound_analyzer
            .create_loudness_meter(channels as u32, sample_rate)
            .unwrap();

        let capacity = (sample_rate as usize * 15 * channels as usize).next_power_of_two();
        app.system_sound_ringbuffer = Arc::new(RingBuffer::with_capacity(capacity));
        app.last_captured_samples_from_ring_buffer = vec![0.; capacity];
    }

    /// Fills the ring buffer with `seconds` seconds of a 500 Hz sine,
    /// interleaved and identical on every channel.
    fn push_sine(ringbuffer: &RingBuffer, sample_rate: u32, channels: u16, seconds: usize) {
        let frames = sample_rate as usize * seconds;
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for frame in 0..frames {
            let sample =
                (frame as f32 * 500.0 * 2.0 * std::f32::consts::PI / sample_rate as f32).sin();
            for _ in 0..channels {
                samples.push(sample);
            }
        }
        ringbuffer.push_slice(&samples);
    }

    #[test]
    fn test_handle_error() {
        let mut app = create_test_app();
        let error_message = "Test error message";

        app.handle_error(error_message.to_string());

        assert_eq!(app.ui.error_text, error_message);
        assert!(app.ui.error_timer.is_some());
    }

    #[test]
    fn test_release_notes_shown_again_on_new_version() {
        let mut app = create_test_app();
        // no state file yet: the notes must be shown
        assert!(app.settings.should_show_release_notes());

        let path =
            std::env::temp_dir().join(format!("soundscope_state_test_{}", std::process::id()));

        // the user dismissed the notes of an older version: an update
        // must bring them back
        fs::write(&path, "release_notes_version=0.0.0\n").unwrap();
        app.load_state(&path, false);
        assert!(app.settings.should_show_release_notes());

        // the notes of the running version were dismissed: stay quiet
        fs::write(
            &path,
            format!("release_notes_version={}\n", env!("CARGO_PKG_VERSION")),
        )
        .unwrap();
        app.load_state(&path, false);
        assert!(!app.settings.should_show_release_notes());

        // pressing Enter marks the current version as seen
        app.settings.release_notes_seen_version = None;
        app.settings.mark_release_notes_seen();
        assert!(!app.settings.should_show_release_notes());

        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_get_explorer_popup_area() {
        let area = Rect::new(0, 0, 100, 50);
        let popup_area = App::get_popup_area_with_percentage(area, 50, 70);

        // Should be centered and smaller than original area
        assert!(popup_area.width <= area.width);
        assert!(popup_area.height <= area.height);
        assert!(popup_area.x >= area.x);
        assert!(popup_area.y >= area.y);
    }

    #[test]
    fn test_get_error_popup_area() {
        let area = Rect::new(0, 0, 100, 60);
        let popup_area = App::get_error_popup_area(area);

        // Should be positioned in the bottom-left portion
        assert!(popup_area.width < area.width);
        assert!(popup_area.height < area.height);
        assert!(popup_area.y > area.y);
    }

    #[test]
    /// Each mode must keep its own waveform window: switching modes
    /// saves the current window and restores the one the target mode
    /// had when it was last active.
    fn test_mode_switch_keeps_per_mode_windows() {
        let mut app = create_test_app();
        assert_eq!(app.waveform.window, 15);

        app.waveform.window = 40; // a big window set in player
        app.set_mode(Mode::Microphone);
        assert_eq!(app.waveform.window, 15);

        app.waveform.window = 7;
        app.set_mode(Mode::Player);
        assert_eq!(app.waveform.window, 40);

        app.set_mode(Mode::Microphone);
        assert_eq!(app.waveform.window, 7);
    }

    #[test]
    fn test_error_timer_logic() {
        let mut app = create_test_app();

        // No error initially
        assert!(app.ui.error_timer.is_none());

        // Set error
        app.handle_error("Test error".to_string());
        let error_time = app.ui.error_timer.unwrap();

        // Error should be recent
        assert!(error_time.elapsed().as_millis() < 100);

        std::thread::sleep(Duration::from_secs_f32(5.01));

        // it does not work since it gets None in render_error_message() but it cant be run without drawing ui
        // assert!(app.ui_settings.error_timer.is_none())

        assert!(error_time.elapsed().as_millis() > 5000);
    }

    #[test]
    fn test_analyze_microphone_input_44100() {
        let mut app = create_test_app();
        let sr = 44100;
        connect_test_microphone(&mut app, 1, sr);
        push_sine(&app.microphone_ringbuffer, sr, 1, 15);

        app.analyze_microphone_input();
        assert_spectrum_peak_near_500hz(&app);
        assert_side_is_silent(&app);
    }

    #[test]
    fn test_analyze_microphone_input_48000() {
        let mut app = create_test_app();
        let sr = 48000;
        connect_test_microphone(&mut app, 1, sr);
        push_sine(&app.microphone_ringbuffer, sr, 1, 15);

        app.analyze_microphone_input();
        assert_spectrum_peak_near_500hz(&app);
        assert_side_is_silent(&app);
    }

    #[test]
    fn test_analyze_microphone_input_96000() {
        let mut app = create_test_app();
        let sr = 96000;
        connect_test_microphone(&mut app, 1, sr);
        push_sine(&app.microphone_ringbuffer, sr, 1, 15);

        app.analyze_microphone_input();
        assert_spectrum_peak_near_500hz(&app);
        assert_side_is_silent(&app);
    }

    #[test]
    fn test_analyze_microphone_input_16000() {
        let mut app = create_test_app();
        // 16 kHz device, e.g. a Bluetooth headset
        let sr = 16000;
        connect_test_microphone(&mut app, 1, sr);
        push_sine(&app.microphone_ringbuffer, sr, 1, 15);

        app.analyze_microphone_input();
        assert_spectrum_peak_near_500hz(&app);
        assert_side_is_silent(&app);
    }

    #[test]
    fn test_analyze_system_sound_input() {
        let mut app = create_test_app();
        let sr = 48000;
        connect_test_system_sound(&mut app, 2, sr);

        // simulate a 16 kHz mono microphone being selected as the input device:
        // system sound analysis must not depend on the microphone's config
        app.device_data.channels = 1;
        app.device_analyzer.create_loudness_meter(1, 16000).unwrap();

        // Fill the buffer with interleaved stereo: L = R = 500 Hz sine
        push_sine(&app.system_sound_ringbuffer, sr, 2, 15);

        app.analyze_microphone_input();
        // L = R means mid = signal and side = silence
        assert_spectrum_peak_near_500hz(&app);
        assert_side_is_silent(&app);

        // the spectrum must span the full 20 Hz..20 kHz axis (48 kHz device),
        // not be cut off at the microphone's Nyquist frequency
        let last_chart_x = app.spectrum.mid_freq.last().unwrap().0;
        assert!(
            last_chart_x > 95.,
            "Spectrum must reach 20 kHz, last chart_x = {last_chart_x}"
        );
    }

    #[test]
    fn test_analyze_microphone_input_stereo() {
        let mut app = create_test_app();
        let sr = 48000;
        connect_test_microphone(&mut app, 2, sr);

        // Fill the buffer with interleaved stereo: L = R = 500 Hz sine
        push_sine(&app.microphone_ringbuffer, sr, 2, 15);

        app.analyze_microphone_input();
        // L = R means mid = signal and side = silence
        assert_spectrum_peak_near_500hz(&app);
        assert_side_is_silent(&app);
    }

    #[test]
    fn test_drain_playback_position_returns_latest_and_empties_channel() {
        // simulate positions piling up in the channel, e.g. while the file
        // was playing in system sound mode
        let (playback_position_tx, playback_position_rx) = channel::unbounded();
        let (player_command_tx, _) = channel::unbounded();
        let (_, audio_file_rx) = channel::unbounded();
        let (_, error_rx) = channel::unbounded();
        let mut app = App::new(
            None,
            player_command_tx,
            audio_file_rx,
            playback_position_rx,
            error_rx,
        )
        .unwrap();

        assert_eq!(app.drain_playback_position(), None);

        for pos in [0, 2048, 4096, 6144, 8192] {
            playback_position_tx.send(pos).unwrap();
        }

        // only the most recent position must be returned, the stale ones
        // discarded, so the visualization jumps straight to the current one
        assert_eq!(app.drain_playback_position(), Some(8192));
        // and the channel must be left empty, so nothing keeps advancing the
        // charts after a pause
        assert_eq!(app.drain_playback_position(), None);
    }

    #[test]
    /// Reproduces the startup bug: a file provided via CLI is loaded before
    /// the first render, but the waveform bins are only allocated (blanked)
    /// by `render`, so the data must be refilled afterwards, otherwise the
    /// waveform stays empty until some user event triggers a re-render.
    fn test_refill_blanked_waveform() {
        let mut app = create_test_app();
        app.settings.mode = Mode::Player;

        let (tx, _rx) = channel::unbounded();
        let mut audio_file = AudioFile::new(tx);
        audio_file.data = Arc::new(crate::audio_player::AudioData {
            title: "test".to_string(),
            samples: (0..44100 * 2)
                .map(|i| (i as f32 / 100. * 0.9).sin())
                .collect(),
            mid_samples: Vec::new(),
            side_samples: Vec::new(),
            sample_rate: 44100,
            duration: Duration::from_secs(1),
            channels: symphonia::core::audio::Channels::FRONT_LEFT
                | symphonia::core::audio::Channels::FRONT_RIGHT,
        });
        app.reset_charts(); // what `select_audio_file` does first
        app.receive_audio_file(audio_file);

        // `receive_audio_file` cannot fill the bins yet: `reset_charts` (from
        // `select_audio_file`) cleared them, and they are only sized by
        // `render`, so `update_waveform_data` is a no-op on an empty buffer
        assert!(app.waveform.waveform.is_empty());

        // simulate what the first render does: allocate the bins, blanked
        app.waveform.waveform = vec![(0., 0.); 200];
        app.waveform.needs_refill = true;

        app.refill_blanked_waveform();

        assert!(!app.waveform.needs_refill);
        assert!(app.ui.needs_render);
        // the bins now hold the actual min/max envelope of the samples
        assert!(app.waveform.waveform.iter().any(|&(_, v)| v != 0.));
    }

    /// Finds the highest peak of the mid spectrum and checks that it is near 500 Hz.
    fn assert_spectrum_peak_near_500hz(app: &App) {
        assert!(!app.spectrum.mid_freq.is_empty());

        let (_, (chart_x, val)) = app
            .spectrum
            .mid_freq
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.1.partial_cmp(&b.1.1).unwrap())
            .unwrap();

        // chart_x is the logarithmic position on the 20 Hz..20000 Hz axis
        let peak_freq = 20. * 1000f64.powf(chart_x / 100.);
        assert!(
            (450.0..=550.0).contains(&peak_freq),
            "Expected spectrum peak near 500 Hz, got {peak_freq} Hz (val {val})"
        );
    }

    /// Checks that the side spectrum contains no signal.
    fn assert_side_is_silent(app: &App) {
        assert!(
            app.spectrum.side_freq.iter().all(|(_, val)| *val < -60.),
            "Expected silent side channel"
        );
    }
}

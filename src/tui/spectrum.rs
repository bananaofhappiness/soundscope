use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize},
    symbols,
    text::{Line, Span, ToSpan},
    widgets::{Axis, Block, BorderType, Chart, Dataset, GraphType},
};

pub const SPECTRUM_TARGET_DBFS: f32 = -14.0;

use crate::tui::{Mode, Settings, theme::SpectrumTheme};

/// Spectrum data for the UI.
pub struct Spectrum {
    pub mid_freq: Vec<(f64, f64)>,
    pub side_freq: Vec<(f64, f64)>,
    /// Gain compensation in dB to normalize track to target LUFS
    pub gain_compensation: f32,
    pub show_mid_freq: bool,
    pub show_side_freq: bool,
}

impl Default for Spectrum {
    fn default() -> Self {
        Self {
            mid_freq: Vec::with_capacity(20000),
            side_freq: Vec::with_capacity(20000),
            gain_compensation: 0.0,
            show_mid_freq: true,
            show_side_freq: false,
        }
    }
}

impl Spectrum {
    pub fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        theme: &SpectrumTheme,
        settings: &Settings,
    ) {
        let s = Style::default().bg(theme.background.unwrap());
        let fg = s.fg(theme.axes_labels.unwrap());
        let ax = s.fg(theme.axes.unwrap());
        let lb = s.fg(theme.labels.unwrap());
        let bd = s.fg(theme.borders.unwrap());
        let mf = s.fg(theme.mid_freq.unwrap());
        let sf = s.fg(theme.side_freq.unwrap());
        let hl = s.fg(theme.highlight.unwrap());
        let x_labels = vec![
            Span::styled("20Hz", fg),
            Span::styled("632.46Hz", fg),
            Span::styled("20kHz", fg),
        ];

        let gain_comp = self.gain_compensation as f64;

        let mid_freq_normalized: Vec<(f64, f64)> = if self.show_mid_freq {
            self.mid_freq
                .iter()
                .map(|(x, y)| (*x, y + gain_comp))
                .collect()
        } else {
            vec![]
        };

        let side_freq_normalized: Vec<(f64, f64)> = if self.show_side_freq {
            self.side_freq
                .iter()
                .map(|(x, y)| (*x, y + gain_comp))
                .collect()
        } else {
            vec![]
        };

        let datasets = vec![
            Dataset::default()
                .marker(symbols::Marker::Braille)
                .graph_type(GraphType::Area)
                .style(mf)
                .fill_to_y(settings.spectrum_lower_bound)
                .data(&mid_freq_normalized),
            Dataset::default()
                .marker(symbols::Marker::Braille)
                .graph_type(GraphType::Area)
                .style(sf)
                .fill_to_y(settings.spectrum_lower_bound)
                .data(&side_freq_normalized),
        ];

        let units = if matches!(settings.mode, Mode::Player) {
            "dBFS (norm.)".to_span().style(fg)
        } else {
            "dBFS".to_span().style(fg)
        };

        let chart = Chart::new(datasets)
            .block(if settings.zen {
                Block::new()
            } else {
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .style(bd)
                    .title(vec![
                        "²".to_span().style(hl).bold(),
                        "spectrum".to_span().style(lb).bold(),
                    ])
                    .title({
                        let mut mid = if self.show_mid_freq {
                            vec![
                                "M".to_span().style(hl).bold(),
                                "id".to_span().bold(),
                                "/".to_span(),
                            ]
                        } else {
                            vec!["M".to_span().style(hl), "id".to_span(), "/".to_span()]
                        };
                        let mut side = if self.show_side_freq {
                            vec!["S".to_span().style(hl).bold(), "ide".to_span().bold()]
                        } else {
                            vec!["S".to_span().style(hl), "ide".to_span()]
                        };
                        mid.append(&mut side);
                        Line::from(mid).right_aligned()
                    })
            })
            .x_axis(
                Axis::default()
                    .title("Hz".to_span().style(fg))
                    .labels(x_labels)
                    .style(ax)
                    .bounds([0., 100.]),
            )
            .y_axis(
                Axis::default()
                    .title(units)
                    .labels(vec![
                        Span::raw(settings.spectrum_lower_bound.to_string()).style(fg),
                        Span::raw(
                            ((settings.spectrum_upper_bound + settings.spectrum_lower_bound)
                                / 2f64)
                                .round()
                                .to_string(),
                        )
                        .style(fg),
                        Span::raw(settings.spectrum_upper_bound.to_string()).style(fg),
                    ])
                    .style(ax)
                    .bounds([settings.spectrum_lower_bound, settings.spectrum_upper_bound]),
            )
            .style(s);

        frame.render_widget(chart, area);
    }
}

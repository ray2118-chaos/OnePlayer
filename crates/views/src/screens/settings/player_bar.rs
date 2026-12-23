use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, Hsla, Pixels, Window, div, linear_color_stop, linear_gradient,
    relative,
};
use i18n::t;
use state::{
    PlayerBarIsland, PlayerBarLayout, TaskbarStripPosition, TaskbarVisualizerColor,
    TaskbarVisualizerStyle,
};
use ui::{ActiveTheme as _, Button, OptionCard, Switch};

use super::rows::{Announced as _, grid};
use super::{Group, Row, SettingsView, Slot};

/// How much of the page a transparent bar's miniature lets through. The real bar is far more
/// solid, but at a thumbnail's size only a thin fill shows that the page runs on under it.
const SEE_THROUGH: f32 = 0.55;

impl SettingsView {
    /// The Player bar page: the layout cards under the page's own title, then when the bar
    /// floats as an island and where, the bar's material and its clock, all in one group.
    pub(super) fn player_bar_groups(&self) -> Vec<Group> {
        vec![
            Group::untitled().cards(Slot::PlayerBarLayout).rows([
                Slot::PlayerBarIsland,
                Slot::PlayerBarIslandPage,
                Slot::PlayerBarTransparent,
                Slot::PlayerBarTimeLeft,
            ]),
            Group::new("settings-group-taskbar-strip").rows([
                Slot::TaskbarStrip,
                Slot::TaskbarStripPosition,
                Slot::TaskbarStripOffset,
                Slot::TaskbarStripLyrics,
                Slot::TaskbarStripCard,
                Slot::TaskbarStripVisualizer,
                Slot::TaskbarStripVisualizerStyle,
                Slot::TaskbarStripVisualizerColor,
                Slot::TaskbarStripVisualizerCustomColor,
            ]),
        ]
    }

    pub(super) fn taskbar_strip_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).taskbar_strip();
        Row::switch(
            t!("settings-taskbar-strip"),
            Switch::new("taskbar-strip-enabled", on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.settings
                        .update(cx, |settings, cx| settings.set_taskbar_strip(!on, cx));
                },
            )),
        )
        .detail(t!("settings-taskbar-strip-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_position_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let chosen = settings.taskbar_strip_position();
        let enabled = settings.taskbar_strip();
        let choices = ui::TabBar::segmented(
            "taskbar-strip-position",
            TaskbarStripPosition::ALL
                .iter()
                .copied()
                .map(|pos| (pos, i18n::lookup(pos.key(), None))),
            chosen,
            cx.listener(|this, pos: &TaskbarStripPosition, _, cx| {
                let pos = *pos;
                this.settings.update(cx, |settings, cx| {
                    settings.set_taskbar_strip_position(pos, cx)
                });
            }),
        )
        .flex_none();
        Row::new(
            t!("settings-taskbar-strip-position"),
            div()
                .when(!enabled, |this| this.opacity(0.5))
                .child(choices.name(t!("settings-taskbar-strip-position")))
                .into_any_element(),
        )
        .detail(t!("settings-taskbar-strip-position-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_lyrics_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let on = settings.taskbar_strip_lyrics();
        let enabled = settings.taskbar_strip();
        Row::switch(
            t!("settings-taskbar-strip-lyrics"),
            Switch::new("taskbar-strip-lyrics", on)
                .disabled(!enabled)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_taskbar_strip_lyrics(!on, cx)
                    });
                })),
        )
        .detail(t!("settings-taskbar-strip-lyrics-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_card_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let on = settings.taskbar_strip_card();
        let enabled = settings.taskbar_strip();
        Row::switch(
            t!("settings-taskbar-strip-card"),
            Switch::new("taskbar-strip-card", on)
                .disabled(!enabled)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings
                        .update(cx, |settings, cx| settings.set_taskbar_strip_card(!on, cx));
                })),
        )
        .detail(t!("settings-taskbar-strip-card-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_offset_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let offset = settings.taskbar_strip_offset();
        let enabled = settings.taskbar_strip();
        let value = match offset {
            0 => "0 px".to_owned(),
            n if n > 0 => format!("+{n} px"),
            n => format!("{n} px"),
        };
        Row::new(
            t!("settings-taskbar-strip-offset"),
            div()
                .flex()
                .items_center()
                .gap_1()
                .when(!enabled, |this| this.opacity(0.5))
                .child(
                    Button::new("taskbar-strip-offset-left")
                        .icon("icons/chevron-left.svg")
                        .tooltip("settings-taskbar-strip-offset-left")
                        .small()
                        .ghost()
                        .disabled(!enabled || offset <= -120)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.settings.update(cx, |settings, cx| {
                                settings.set_taskbar_strip_offset(offset - 4, cx)
                            });
                        })),
                )
                .child(
                    div()
                        .min_w(gpui::px(54.))
                        .text_center()
                        .text_sm()
                        .text_color(cx.theme().foreground)
                        .child(value),
                )
                .child(
                    Button::new("taskbar-strip-offset-right")
                        .icon("icons/chevron-right.svg")
                        .tooltip("settings-taskbar-strip-offset-right")
                        .small()
                        .ghost()
                        .disabled(!enabled || offset >= 120)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.settings.update(cx, |settings, cx| {
                                settings.set_taskbar_strip_offset(offset + 4, cx)
                            });
                        })),
                )
                .when(offset != 0, |this| {
                    this.child(
                        Button::new("taskbar-strip-offset-reset")
                            .label(t!("settings-download-folder-reset"))
                            .small()
                            .ghost()
                            .disabled(!enabled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings.update(cx, |settings, cx| {
                                    settings.set_taskbar_strip_offset(0, cx)
                                });
                            })),
                    )
                })
                .into_any_element(),
        )
        .detail(t!("settings-taskbar-strip-offset-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_visualizer_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let on = settings.taskbar_strip_visualizer();
        let enabled = settings.taskbar_strip();
        Row::switch(
            t!("settings-taskbar-strip-visualizer"),
            Switch::new("taskbar-strip-visualizer", on)
                .disabled(!enabled)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_taskbar_strip_visualizer(!on, cx)
                    });
                })),
        )
        .detail(t!("settings-taskbar-strip-visualizer-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_visualizer_style_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let chosen = settings.taskbar_strip_visualizer_style();
        let enabled = settings.taskbar_strip() && settings.taskbar_strip_visualizer();
        let choices = ui::TabBar::segmented(
            "taskbar-strip-vis-style",
            TaskbarVisualizerStyle::ALL
                .iter()
                .copied()
                .map(|style| (style, i18n::lookup(style.key(), None))),
            chosen,
            cx.listener(|this, style: &TaskbarVisualizerStyle, _, cx| {
                let style = *style;
                this.settings.update(cx, |settings, cx| {
                    settings.set_taskbar_strip_visualizer_style(style, cx)
                });
            }),
        )
        .flex_none();
        Row::new(
            t!("settings-taskbar-vis-style"),
            div()
                .when(!enabled, |this| this.opacity(0.5))
                .child(choices.name(t!("settings-taskbar-vis-style")))
                .into_any_element(),
        )
        .detail(t!("settings-taskbar-vis-style-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_visualizer_color_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let chosen = settings.taskbar_strip_visualizer_color();
        let enabled = settings.taskbar_strip() && settings.taskbar_strip_visualizer();
        let choices = ui::TabBar::segmented(
            "taskbar-strip-vis-color",
            TaskbarVisualizerColor::ALL
                .iter()
                .copied()
                .map(|color| (color, i18n::lookup(color.key(), None))),
            chosen,
            cx.listener(|this, color: &TaskbarVisualizerColor, _, cx| {
                let color = *color;
                this.settings.update(cx, |settings, cx| {
                    settings.set_taskbar_strip_visualizer_color(color, cx)
                });
            }),
        )
        .flex_none();
        Row::new(
            t!("settings-taskbar-vis-color"),
            div()
                .when(!enabled, |this| this.opacity(0.5))
                .child(choices.name(t!("settings-taskbar-vis-color")))
                .into_any_element(),
        )
        .detail(t!("settings-taskbar-vis-color-detail"))
        .into_any_element()
    }

    pub(super) fn taskbar_strip_visualizer_custom_color_row(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let settings = self.settings.read(cx);
        let hex = settings.taskbar_strip_visualizer_custom_color().to_owned();
        let enabled = settings.taskbar_strip() && settings.taskbar_strip_visualizer();
        let swatch_color = parse_hex_hsla(&hex).unwrap_or_else(|| cx.theme().primary);
        const SWATCHES: [&str; 8] = [
            "#1db954", // Spotify green
            "#ff3b30", // YouTube red
            "#5865f2", // Blurple
            "#38bdf8", // Sky cyan
            "#a855f7", // Electric violet
            "#ff6b6b", // Coral
            "#f59e0b", // Amber gold
            "#34d399", // Mint
        ];

        Row::new(
            t!("settings-taskbar-vis-custom-color"),
            div()
                .flex()
                .items_center()
                .gap_2()
                .when(!enabled, |this| this.opacity(0.5))
                .children(SWATCHES.iter().enumerate().map(|(i, code)| {
                    let fill = parse_hex_hsla(code).unwrap_or_else(|| cx.theme().primary);
                    let selected = settings.taskbar_strip_visualizer_color()
                        == TaskbarVisualizerColor::Custom
                        && hex.eq_ignore_ascii_case(code);
                    div()
                        .id(("vis-swatch", i))
                        .size(gpui::px(18.))
                        .rounded_full()
                        .bg(fill)
                        .cursor_pointer()
                        .border_2()
                        .border_color(match selected {
                            true => cx.theme().foreground,
                            false => cx.theme().border.opacity(0.4),
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let val = (*code).to_owned();
                            this.vis_color_input
                                .update(cx, |input, cx| input.set_text(val.clone(), cx));
                            this.settings.update(cx, |settings, cx| {
                                settings.set_taskbar_strip_visualizer_custom_color(val, cx);
                                settings.set_taskbar_strip_visualizer_color(
                                    TaskbarVisualizerColor::Custom,
                                    cx,
                                );
                            });
                        }))
                }))
                .child(
                    div()
                        .size(gpui::px(18.))
                        .rounded(gpui::px(4.))
                        .bg(swatch_color)
                        .border_1()
                        .border_color(cx.theme().border),
                )
                .child(div().w(gpui::px(88.)).child(self.vis_color_input.clone()))
                .into_any_element(),
        )
        .detail(t!("settings-taskbar-vis-custom-color-detail"))
        .into_any_element()
    }

    /// When the bar floats as an island, as one segmented control.
    pub(super) fn player_bar_island_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let chosen = self.settings.read(cx).player_bar_island();
        let choices = ui::TabBar::segmented(
            "player-bar-island",
            PlayerBarIsland::ALL.map(|island| (island, i18n::lookup(island.key(), None))),
            chosen,
            cx.listener(|this, island: &PlayerBarIsland, _, cx| {
                let island = *island;
                this.settings.update(cx, |settings, cx| {
                    settings.set_player_bar_island(island, cx)
                });
            }),
        )
        .flex_none();
        Row::new(
            t!("settings-player-bar-island"),
            choices
                .name(t!("settings-player-bar-island"))
                .into_any_element(),
        )
        .detail(t!("settings-player-bar-island-detail"))
        .into_any_element()
    }

    /// Whether the island stands in the middle of the page or of the window. The switch stands
    /// held while the bar never floats, since there is no island to place.
    pub(super) fn player_bar_island_page_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let on = settings.player_bar_island_page();
        let island = settings.player_bar_island() != PlayerBarIsland::Off;
        Row::switch(
            t!("settings-player-bar-island-page"),
            Switch::new("player-bar-island-page", on)
                .disabled(!island)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_player_bar_island_page(!on, cx);
                    });
                })),
        )
        .detail(match island {
            true => t!("settings-player-bar-island-page-detail"),
            false => t!("settings-player-bar-island-page-needs-island"),
        })
        .into_any_element()
    }

    pub(super) fn player_bar_time_left_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).player_bar_time_left();
        Row::switch(
            t!("settings-player-bar-time-left"),
            Switch::new("player-bar-time-left", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings.update(cx, |settings, cx| {
                    settings.set_player_bar_time_left(!on, cx);
                });
            })),
        )
        .detail(t!("settings-player-bar-time-left-detail"))
        .into_any_element()
    }

    /// Miniature layouts share the saved choice with the actual workspace player bar, and float
    /// as islands while the bar may. Compact cannot be chosen then, since the bar draws it as
    /// classic, and its card shows the bar along the window's foot that it comes back as.
    pub(super) fn player_bar_cards(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let chosen = self.settings.read(cx).player_bar_layout();
        let transparent = self.settings.read(cx).player_bar_translucent();
        let island = self.settings.read(cx).player_bar_island() != PlayerBarIsland::Off;
        let height = cx.theme().metrics.list_row * 1.6;
        grid(PlayerBarLayout::ALL.len() as u16, window, cx)
            .children(
                PlayerBarLayout::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(place, layout)| {
                        let held = island && layout == PlayerBarLayout::Compact;
                        OptionCard::new(layout.id())
                            .choice(
                                i18n::lookup(layout.key(), None),
                                layout == chosen,
                                place,
                                PlayerBarLayout::ALL.len(),
                            )
                            .thumb_height(height)
                            .thumb(sketch(layout, island && !held, transparent, height, cx))
                            .label(i18n::lookup(layout.key(), None))
                            .selected(layout == chosen)
                            .disabled(held)
                            .when(held, |card| {
                                card.tooltip("settings-player-bar-compact-needs-bar")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.update(cx, |settings, cx| {
                                    settings.set_player_bar_layout(layout, cx);
                                });
                            }))
                    }),
            )
            .into_any_element()
    }

    /// Explains that transparency also moves the page behind the player bar. The switch stands
    /// off and held while Blur UI is off, since the bar cannot be see-through without it.
    pub(super) fn player_bar_transparent_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let on = settings.player_bar_transparent();
        let blur = settings.blur();
        Row::switch(
            t!("settings-player-bar-transparent"),
            Switch::new("player-bar-transparent", on && blur)
                .disabled(!blur)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_player_bar_transparent(!on, cx);
                    });
                })),
        )
        .detail(match blur {
            true => t!("settings-player-bar-transparent-detail"),
            false => t!("settings-player-bar-transparent-needs-blur"),
        })
        .into_any_element()
    }
}

/// A still miniature of a page and its player bar, `height` tall. The page is placed in
/// proportions of the thumbnail and the bar in flex rows sized from `height`, so the bar's
/// pieces stay centred on one line whatever width the settings column gives the card. The
/// page runs on under the bar, which shows it through while `transparent` and stands on the
/// chrome's colour, as the real bar does, while not. As an `island` the bar floats as a pill.
fn sketch(
    layout: PlayerBarLayout,
    island: bool,
    transparent: bool,
    height: Pixels,
    cx: &App,
) -> Div {
    let theme = *cx.theme();
    let radius = theme.radius * 0.25;
    let ink = theme.foreground.opacity(0.6);
    let muted = theme.muted_foreground.opacity(0.4);
    // The island's pill is as low as the minimal row in every layout, its seek line slim.
    let bar = height
        * match (island, layout) {
            (true, _) | (false, PlayerBarLayout::Minimal) => 0.3,
            (false, PlayerBarLayout::Compact) => 0.26,
            (false, PlayerBarLayout::Classic | PlayerBarLayout::Centered) => 0.34,
        };
    let gap = height * 0.06;
    let title = height * 0.035;
    let line = height * 0.025;

    // A full-height bar keeps its cover well inside its height, as the real bar does around a
    // row-sized cover. The compact bar is about as tall as its cover.
    let cover_side = bar
        * match layout {
            PlayerBarLayout::Classic | PlayerBarLayout::Centered => 0.6,
            PlayerBarLayout::Compact | PlayerBarLayout::Minimal => 0.7,
        };
    let cover = div()
        .flex_none()
        .size(cover_side)
        .rounded(radius)
        .bg(theme.primary.opacity(0.6));
    let details = |centered: bool| {
        div()
            .flex()
            .flex_col()
            .when(centered, |this| this.items_center())
            .gap(title)
            .child(stroke(0.8, title, ink, radius))
            .child(stroke(0.55, line, muted, radius))
    };
    let seek = div()
        .relative()
        .w_full()
        .h(line)
        .rounded(radius)
        .bg(muted)
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .h_full()
                .w(relative(0.4))
                .rounded(radius)
                .bg(ink),
        );
    let sound = |width: f32| {
        div()
            .flex()
            .justify_end()
            .child(stroke(width, line, muted, radius))
    };

    // The island floats clear of the thumbnail's edges as a pill, its end marks set in from its
    // round ends. A bar spans the thumbnail.
    let panel = div()
        .absolute()
        .h(bar)
        .flex()
        .items_center()
        .gap(gap)
        .border_color(theme.border)
        .map(|panel| match island {
            true => panel
                .bottom(gap)
                .left(gap * 2.)
                .right(gap * 2.)
                .px(bar * 0.3)
                .rounded(bar / 2.)
                .border_1(),
            false => panel.bottom_0().w_full().px(gap).border_t_1(),
        })
        .map(|panel| match (transparent, island) {
            (true, _) => panel.bg(theme.popover.opacity(SEE_THROUGH)),
            (false, true) => panel.bg(theme.popover),
            (false, false) => panel.bg(theme.sidebar),
        });
    let panel = match layout {
        PlayerBarLayout::Classic => panel
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(gap)
                    .child(cover)
                    .child(details(false).flex_1().min_w_0()),
            )
            .child(
                div()
                    .w(relative(0.3))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(gap * 0.6)
                    .child(transport(height, cx))
                    .child(seek),
            )
            .child(sound(0.5).flex_1()),
        PlayerBarLayout::Centered => panel
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(gap)
                    .child(cover)
                    .child(transport(height, cx)),
            )
            .child(
                div()
                    .w(relative(0.3))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(gap * 0.6)
                    .child(details(true).w_full())
                    .child(seek),
            )
            .child(sound(0.5).flex_1()),
        PlayerBarLayout::Compact => panel
            .child(cover)
            .child(details(false).w(relative(0.14)))
            .child(transport(height, cx))
            .child(div().flex_1().child(seek))
            .child(sound(1.).w(relative(0.12))),
        // The cover and title sit over the seek line, all three small enough to share the pill's
        // height, with the tools after them as marks like the transport's.
        PlayerBarLayout::Minimal => panel
            .child(transport(height, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(title)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(gap * 0.6)
                            .child(
                                div()
                                    .flex_none()
                                    .size(bar * 0.4)
                                    .rounded(radius)
                                    .bg(theme.primary.opacity(0.6)),
                            )
                            .child(details(false).flex_1().min_w_0()),
                    )
                    .child(seek),
            )
            .child(transport(height, cx)),
    };
    // Under the island the page fades into its own colour, the way it does in the window.
    let fade = island.then(|| {
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(bar + gap * 2.)
            .bg(linear_gradient(
                180.,
                linear_color_stop(theme.background.opacity(0.), 0.),
                linear_color_stop(theme.background, 0.7),
            ))
    });

    div()
        .relative()
        .size_full()
        .bg(theme.background)
        .child(tile([0.05, 0.10, 0.35, 0.05], muted, radius))
        .children((0..4).map(|index| {
            tile(
                [0.05 + index as f32 * 0.24, 0.28, 0.18, 0.72],
                theme.primary.opacity(0.15),
                radius,
            )
        }))
        .children(fade)
        .child(panel)
}

/// One block of the page behind the bar, placed in proportions of the thumbnail.
fn tile([left, top, width, height]: [f32; 4], fill: Hsla, radius: Pixels) -> Div {
    div()
        .absolute()
        .left(relative(left))
        .top(relative(top))
        .w(relative(width))
        .h(relative(height))
        .rounded(radius)
        .bg(fill)
}

/// A line of text or a level in the bar, `width` of its slot across and `thickness` tall.
fn stroke(width: f32, thickness: Pixels, fill: Hsla, radius: Pixels) -> Div {
    div()
        .w(relative(width))
        .h(thickness)
        .rounded(radius)
        .bg(fill)
}

/// Parses `#RRGGBB` or `RRGGBB` into an `Hsla` color for the custom visualizer swatch preview.
fn parse_hex_hsla(hex: &str) -> Option<Hsla> {
    let trimmed = hex.trim();
    let raw = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if raw.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some(
        gpui::Rgba {
            r: r as f32 / 255.,
            g: g as f32 / 255.,
            b: b as f32 / 255.,
            a: 1.,
        }
        .into(),
    )
}

/// Three muted marks that suggest the playback buttons without drawing the live icons.
fn transport(height: Pixels, cx: &App) -> Div {
    let theme = cx.theme();
    let mark = height * 0.07;
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(mark * 0.8)
        .children((0..3).map(|_| {
            div()
                .size(mark)
                .rounded(theme.radius * 0.15)
                .bg(theme.muted_foreground.opacity(0.45))
        }))
}

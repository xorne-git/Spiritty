use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};
use unicode_width::UnicodeWidthChar;

use crate::{
    app::{App, Focus, MessageRole},
    i18n::{I18nKey, Language},
    ui::{get_spinner_char, key_pill},
};

pub struct ChatPanel<'a> {
    app: &'a App,
}

impl<'a> ChatPanel<'a> {
    pub fn new(app: &'a App) -> Self {
        Self { app }
    }

    pub fn render_panel(self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        if area.height < 5 || area.width < 6 {
            return None;
        }

        let lang = self.app.config.get_language();
        let palette = self.app.theme.palette();
        let is_focused = self.app.focus == Focus::Chat;
        // (spinner glyph resolved inside compose_assistant_message from the frame)
        let title_text = format!(
            "{}· {}",
            crate::brand::brand_title(env!("CARGO_PKG_VERSION")),
            self.app.current_session.short_id()
        );

        // 1. Dynamic prompt input sizing & line wrapping:
        // Default to 1 line for compactness. Expands to 2 lines when content overflows,
        // then scrolls vertically beyond 2 lines to keep the active cursor line visible.
        let prompt_pad_x = area.left() + 2;
        let prompt_text_width = area.width.saturating_sub(4);
        let cursor_byte_pos = self.app.cursor_pos.min(self.app.chat_input.len());

        let (cursor_row, cursor_col, total_input_lines) = compute_prompt_cursor_and_lines(
            &self.app.chat_input,
            cursor_byte_pos,
            prompt_text_width as usize,
        );

        let is_top_of_horizontal_split = self.app.split_orientation
            == crate::config::SplitOrientation::Horizontal
            && !self.app.split_swapped;
        let bottom_pad: u16 = if is_top_of_horizontal_split { 1 } else { 0 };
        let effective_bottom = area.bottom().saturating_sub(bottom_pad);

        let max_input_height = if area.height >= 5 + bottom_pad { 2 } else { 1 };
        let needed_input_height = total_input_lines.clamp(1, max_input_height);

        // 1b. Compact image preview (Ctrl+Shift+V) — a status line + a small half-block
        // rendering above the input. A fixed 8-row budget unless the panel is too short.
        let has_pending_image = self.app.pending_image.is_some();
        let preview_budget = if has_pending_image {
            (area.height / 4).clamp(3, 8)
        } else {
            0
        };
        let preview_rows = if has_pending_image && preview_budget >= 3 {
            preview_budget.saturating_sub(1) // one row reserved for the status caption
        } else {
            0
        };

        // 2. Render Floating Header Title on Chat Panel (1 char padding)
        buf.set_string(
            area.left() + 1,
            area.top(),
            &title_text,
            Style::default()
                .fg(if is_focused {
                    palette.accent_primary
                } else {
                    palette.border_unfocused
                })
                .add_modifier(Modifier::BOLD),
        );

        // 2b. Live voice badge next to the title while dictating, so the user can see the
        // sentence is being recorded / transcribed (100% local).
        let voice_badge = match self.app.voice_state {
            crate::voice::VoiceState::Recording => {
                Some((lang.t(I18nKey::VoiceBadgeRecording), Color::Red))
            }
            crate::voice::VoiceState::Transcribing => {
                Some((lang.t(I18nKey::VoiceBadgeTranscribing), Color::Yellow))
            }
            _ => None,
        };
        if let Some((label, color)) = voice_badge {
            let title_w = str_visual_width(&title_text) as u16;
            let label_w = str_visual_width(label) as u16;
            let x = area.left() + 1 + title_w + 2;
            if x + label_w <= area.right() {
                buf.set_string(
                    x,
                    area.top(),
                    label,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                );
            }
        }

        // 3. Define content areas (no left, right or bottom borders)
        let preview_zone = preview_rows.saturating_add(1); // preview rows + status caption
        let prompt_total_zone = needed_input_height
            .saturating_add(1)
            .saturating_add(preview_zone)
            .saturating_add(bottom_pad);
        let messages_box_height = area.height.saturating_sub(prompt_total_zone + 1);

        let messages_area = Rect {
            x: prompt_pad_x,
            y: area.top() + 1,
            width: prompt_text_width,
            height: messages_box_height,
        };

        let preview_sep_y = effective_bottom
            .saturating_sub(needed_input_height + 1 + preview_zone);
        let preview_y = effective_bottom
            .saturating_sub(needed_input_height + 1 + preview_rows);
        let preview_area = Rect {
            x: prompt_pad_x,
            y: preview_y,
            width: prompt_text_width,
            height: preview_rows,
        };
        let prompt_sep_y = effective_bottom.saturating_sub(needed_input_height + 1);
        let prompt_y = effective_bottom.saturating_sub(needed_input_height);
        let input_area = Rect {
            x: prompt_pad_x,
            y: prompt_y,
            width: prompt_text_width,
            height: needed_input_height,
        };

        // 4. Render Messages History through the per-message render cache.
        //
        // Two-pass design (AGENTS.md: "Limiter les allocations inutiles dans la
        // boucle d'événement"): pass A validates cached compositions and
        // rebuilds only what actually changed; pass B clones just the visible
        // row window into the widget. Steady-state frame cost is O(visible
        // rows), not O(chat history).
        let generating = self.app.agent.is_generating;
        let has_pending_approval = self.app.pending_tool_approval.is_some();
        let total_messages = self.app.messages.len();
        let gen_key = crate::app::ChatGenKey {
            width: messages_area.width,
            flags: ((u8::from(lang == Language::Fr)) << 1) | u8::from(self.app.debug),
            theme: palette.id as u8,
        };

        // Elapsed since the model started the current turn — the live "deep diving"
        // reflection timer ("temps total de réflexion depuis la dernière interaction").
        let think_elapsed = if generating {
            self.app.generation_start_time.map(|t| t.elapsed())
        } else {
            None
        };

        // ---- Pass A: fill cache misses / invalidate stale entries -------------
        let mut history_rows_total: u16 = 0;
        let mut content_top: u16 = 0;
        let mut msg_geo: Vec<(u16, u16)> = Vec::with_capacity(total_messages);
        self.app.chat_thought_hits.borrow_mut().clear();
        {
            let mut cache = self.app.chat_render_cache.borrow_mut();
            cache.begin_frame(gen_key, total_messages);

            for (idx, msg) in self.app.messages.iter().enumerate() {
                let is_last = idx + 1 == total_messages;
                let role_tag = match msg.role {
                    MessageRole::System => 0u8,
                    MessageRole::User => 1,
                    MessageRole::Assistant => 2,
                };
                let byte_len = msg.content.len();

                // Filter parity with the former inline loop: raw `[RÉSULTAT…]`
                // dumps stay hidden outside debug mode, whatever their role.
                let skipped = !self.app.debug && msg.content.starts_with("[RÉSULTAT");
                let is_tail_assistant = is_last && role_tag == 2;
                let want_expanded = self.app.expanded_thought == Some(idx);

                let cached_fresh = cache
                    .entry(idx)
                    .map(|e| {
                        e.generation == gen_key
                            && e.role_tag == role_tag
                            && e.byte_len == byte_len
                            && e.expanded == want_expanded
                            && !(is_tail_assistant
                                && (generating || e.pending_flag != has_pending_approval))
                    })
                    .unwrap_or(false);

                let rows_now: u16;
                if !cached_fresh {
                    let lines_built: Vec<Line<'static>> = if skipped {
                        Vec::new()
                    } else {
                        compose_single_message(
                            &msg.role,
                            &msg.content,
                            messages_area.width,
                            is_last,
                            generating,
                            has_pending_approval,
                            self.app
                                .pending_tool_approval
                                .as_ref()
                                .map(|p| p.command.as_str()),
                            self.app.spinner_frame,
                            think_elapsed,
                            want_expanded,
                            lang,
                            &palette,
                        )
                    };
                    // Authoritative wrapped row count from ratatui itself (the SIMULATED
                    // compute_wrapped_lines_count undercounted on tables/heredocs/wide
                    // glyphs, which both broke max_scroll and would break click hit-testing).
                    rows_now = Paragraph::new(lines_built.clone())
                        .wrap(Wrap { trim: false })
                        .line_count(messages_area.width) as u16;

                    // Always store, including the streaming tail: pass B clones
                    // widget input FROM the cache, so a missing tail entry would
                    // render as blank rows while the scroll counter still counts
                    // them ("scrolling into empty space" bug). Staleness is not a
                    // concern — `cached_fresh` above already recomposes the live
                    // tail on every frame while generating.
                    let has_thought =
                        role_tag == 2 && !skipped && has_visible_thought(&msg.content);
                    let slot = cache.slot_mut(idx);
                    *slot = Some(crate::app::ChatCacheEntry {
                        generation: gen_key,
                        role_tag,
                        byte_len,
                        pending_flag: has_pending_approval,
                        expanded: want_expanded,
                        has_thought,
                        rows: rows_now,
                        lines: lines_built,
                    });
                } else {
                    rows_now = cache.entry(idx).map(|e| e.rows).unwrap_or(0);
                }

                // Click target for expand/collapse: the "💭 Réflexion · " toggle line is the
                // FIRST row of the message content (assistant messages with reasoning).
                // When collapsed, the row right below it is the message's blank
                // separator — folding it into the target gives a forgiving 2-row
                // click zone (a 1-row target felt random in practice); when expanded,
                // that row is real reasoning text and must stay selectable.
                let msg_has_thought = cache.entry(idx).map(|e| e.has_thought).unwrap_or(false);
                if role_tag == 2 && !skipped && msg_has_thought {
                    let hit_bottom = if want_expanded {
                        content_top.saturating_add(1)
                    } else {
                        content_top.saturating_add(2)
                    };
                    self.app
                        .chat_thought_hits
                        .borrow_mut()
                        .push((idx, content_top, hit_bottom));
                }

                msg_geo.push((content_top, rows_now));
                content_top = content_top.saturating_add(rows_now);
                history_rows_total = history_rows_total.saturating_add(rows_now);
            }
        }

        // ---- Dynamic segment: pending permission card (kept out of the cache --
        // because its lifetime, footer pills and badge react to live consent state).
        let approval_lines: Vec<Line<'static>> = self
            .app
            .pending_tool_approval
            .as_ref()
            .map_or_else(Vec::new, |pending| {
                compose_approval_card(&pending.command, messages_area.width, lang)
            });
        let approval_rows = compute_wrapped_lines_count(&approval_lines, messages_area.width);

        // ---- Pass B: assemble ONLY the visible row window from cached compositions.
        //
        // The former implementation concatenated the WHOLE history (thousands of
        // rows) into one Paragraph and called `line_count` on it every frame to
        // derive the scroll geometry. With long sessions (1000+ messages, ~10k
        // wrapped rows) both that count and the scrolled render re-wrap every
        // preceding row each frame — bottom-anchored at 11 fps this pegged a CPU
        // core while the LLM streamed ("ça rame à mort" report).
        //
        // Each message's wrapped row count is authoritative (ratatui `line_count`
        // per message, cached in pass A) and sums exactly to the whole-paragraph
        // count — the old divergence came from the previously *simulated* wrap
        // counter, since removed. So we:
        //   • derive max_scroll from the summed rows (O(messages), no wrapping)
        //   • render only the messages overlapping the visible window, scrolled
        //     by the offset within the window (O(visible rows))
        let content_visual_lines = history_rows_total.saturating_add(approval_rows);

        // Preliminary scroll calculation using full messages_area height
        let prelim_visible_height = messages_area.height;
        let prelim_max_scroll = content_visual_lines.saturating_sub(prelim_visible_height);
        let prelim_scroll_from_bottom = self.app.chat_scroll_from_bottom.min(prelim_max_scroll);
        let prelim_scroll_offset = prelim_max_scroll.saturating_sub(prelim_scroll_from_bottom);
        let prelim_window_end = prelim_scroll_offset.saturating_add(prelim_visible_height);

        let mut prelim_lo = 0usize;
        while prelim_lo < msg_geo.len() && msg_geo[prelim_lo].0 + msg_geo[prelim_lo].1 <= prelim_scroll_offset {
            prelim_lo += 1;
        }
        let mut prelim_hi = prelim_lo;
        while prelim_hi < msg_geo.len() && msg_geo[prelim_hi].0 < prelim_window_end {
            prelim_hi += 1;
        }

        // Check if ANY real user prompt is visible in the viewport
        let any_user_prompt_visible = (prelim_lo..prelim_hi.min(total_messages))
            .any(|i| is_pinnable_user_prompt(&self.app.messages[i]));

        // If no user prompt is visible in the viewport and there is a preceding prompt,
        // pin it as a sticky header at the top of the chat area.
        let pinned_user_idx = if messages_area.height >= 6 && !any_user_prompt_visible {
            (0..prelim_lo)
                .rev()
                .find(|&i| is_pinnable_user_prompt(&self.app.messages[i]))
        } else {
            None
        };

        let (active_messages_area, pinned_area) = if let Some(u_idx) = pinned_user_idx {
            let p_area = Rect {
                x: messages_area.x,
                y: messages_area.y,
                width: messages_area.width,
                height: 1,
            };
            let m_area = Rect {
                x: messages_area.x,
                y: messages_area.y.saturating_add(1),
                width: messages_area.width,
                height: messages_area.height.saturating_sub(1),
            };
            let content_top = msg_geo.get(u_idx).map(|g| g.0).unwrap_or(0);
            *self.app.chat_pinned_hit.borrow_mut() = Some((p_area, u_idx, content_top));
            (m_area, Some(p_area))
        } else {
            *self.app.chat_pinned_hit.borrow_mut() = None;
            (messages_area, None)
        };

        let visible_height = active_messages_area.height;
        let max_scroll = content_visual_lines.saturating_sub(visible_height);
        let scroll_from_bottom = self.app.chat_scroll_from_bottom.min(max_scroll);
        let scroll_offset = max_scroll.saturating_sub(scroll_from_bottom);
        *self.app.chat_messages_geo.borrow_mut() = (active_messages_area, scroll_offset);

        // Build the visible row window: the first message whose rows reach past
        // `scroll_offset` (i.e. the top of the viewport) through the last message
        // starting above the bottom of the viewport. Only these are materialized
        // into the render Paragraph — O(visible), not O(entire history).
        let window_end = scroll_offset.saturating_add(visible_height);
        let mut lo = 0usize;
        while lo < msg_geo.len() && msg_geo[lo].0 + msg_geo[lo].1 <= scroll_offset {
            lo += 1;
        }
        let mut hi = lo;
        while hi < msg_geo.len() && msg_geo[hi].0 < window_end {
            hi += 1;
        }
        let subset_start_row = msg_geo.get(lo).map(|g| g.0).unwrap_or(history_rows_total);
        let mut visible_lines: Vec<Line<'static>> = Vec::with_capacity(visible_height as usize + 8);
        {
            let cache = self.app.chat_render_cache.borrow();
            for idx in lo..hi {
                if let Some(seg) = cache.entry_lines(idx) {
                    visible_lines.extend(seg.iter().cloned());
                }
            }
        }
        // The approval card lives below the history; only materialize it when the
        // viewport reaches it.
        if hi == total_messages && window_end > history_rows_total {
            visible_lines.extend(approval_lines);
        }

        let messages_paragraph = Paragraph::new(visible_lines).wrap(Wrap { trim: false });
        messages_paragraph
            .scroll((scroll_offset.saturating_sub(subset_start_row), 0))
            .render(active_messages_area, buf);

        if let (Some(u_idx), Some(p_area)) = (pinned_user_idx, pinned_area) {
            render_pinned_prompt(&self.app.messages[u_idx], p_area, buf, lang, &palette);
        }

        // Render scroll indicator badge on the top border (liseret)
        if area.width > 25 {
            let (badge_text, badge_style) = if scroll_from_bottom > 0 {
                (
                    format!(" ▲ -{} / {} l. ", scroll_from_bottom, content_visual_lines),
                    Style::default()
                        .bg(Color::Cyan)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                (
                    format!(" 📜 {} l. ", content_visual_lines),
                    Style::default().fg(if is_focused {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    }),
                )
            };

            let badge_len = unicode_width::UnicodeWidthStr::width(badge_text.as_str()) as u16;
            let badge_x = area.right().saturating_sub(badge_len + 1);
            let badge_y = area.top();
            buf.set_string(badge_x, badge_y, &badge_text, badge_style);
        }

        // 5. Render horizontal prompt divider liseret above input zone (1px centered line, 1 space margin at right)
        let prompt_div_style = Style::default().fg(Color::Rgb(40, 55, 75));
        for x in area.left()..area.right().saturating_sub(1) {
            buf.set_string(x, prompt_sep_y, "─", prompt_div_style);
        }

        // Render Search Bar Overlay if Ctrl+F is active
        if self.app.chat_search_active {
            let matches = self.app.find_search_matches();
            let match_text = if matches.is_empty() {
                if self.app.chat_search_query.is_empty() {
                    " (0) ".to_string()
                } else {
                    " (0 résultat) ".to_string()
                }
            } else {
                format!(
                    " ({}/{}) ",
                    self.app.chat_search_match_idx + 1,
                    matches.len()
                )
            };

            let search_line = Line::from(vec![
                Span::styled(" 🔍 ", Style::default().fg(Color::Yellow)),
                Span::styled(
                    &self.app.chat_search_query,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("▌", Style::default().fg(Color::Yellow)),
                Span::styled(
                    match_text,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    " [Enter: Suiv | Shift+Enter: Préc | Esc: Fermer] ",
                    Style::default().fg(Color::DarkGray),
                ),
            ]);

            buf.set_line(
                area.left() + 1,
                prompt_sep_y,
                &search_line,
                area.width.saturating_sub(2),
            );
        }

        // 6. Render Vertical Accent Bar (using left half block ▌)
        let bar_style = if is_focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        for y in input_area.top()..input_area.bottom() {
            buf.set_string(area.left(), y, "▌", bar_style);
        }

        let current_scroll = self.app.chat_input_scroll.get();
        let new_scroll = if cursor_row < current_scroll {
            cursor_row
        } else if cursor_row >= current_scroll.saturating_add(needed_input_height) {
            cursor_row.saturating_sub(needed_input_height.saturating_sub(1))
        } else {
            current_scroll
        };
        let max_scroll = total_input_lines.saturating_sub(needed_input_height);
        let input_scroll = new_scroll.min(max_scroll);
        self.app.chat_input_scroll.set(input_scroll);

        if self.app.chat_input.is_empty() {
            let (placeholder_line, alignment) = if self.app.pending_tool_approval.is_some() {
                // A tool is awaiting approval — invite the user to answer (no "Esc / Stop" here,
                // the input keeps focus so they can just type oui / non).
                (
                    Line::from(vec![
                        Span::styled(
                            format!("{} ", get_spinner_char(self.app.spinner_frame)),
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            if lang == Language::Fr {
                                "Demande d'autorisation — [ Enter ] autoriser · [ Esc ] refuser"
                            } else {
                                "Permission request — [ Enter ] approve · [ Esc ] decline"
                            },
                            Style::default().fg(Color::Yellow),
                        ),
                    ]),
                    Alignment::Center,
                )
            } else if self.app.agent.is_generating {
                (
                    Line::from(vec![
                        Span::styled(
                            format!("{} ", get_spinner_char(self.app.spinner_frame)),
                            Style::default()
                                .fg(Color::LightRed)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("[ ", Style::default().fg(Color::LightRed)),
                        Span::styled(
                            "Esc",
                            Style::default()
                                .fg(Color::LightRed)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(" ]", Style::default().fg(Color::LightRed)),
                        Span::styled(
                            if lang == Language::Fr {
                                " Arrêter"
                            } else {
                                " Stop"
                            },
                            Style::default().fg(Color::LightRed),
                        ),
                    ]),
                    Alignment::Center,
                )
            } else if self.app.messages.is_empty() {
                (
                    Line::from(vec![Span::styled(
                        lang.t(I18nKey::ChatInputPlaceholder),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                    Alignment::Left,
                )
            } else {
                (Line::from(""), Alignment::Left)
            };
            let p = Paragraph::new(placeholder_line)
                .alignment(alignment)
                .wrap(Wrap { trim: false });
            p.render(input_area, buf);
        } else {
            let input_paragraph = Paragraph::new(self.app.chat_input.as_str())
                .wrap(Wrap { trim: false })
                .scroll((input_scroll, 0))
                .style(Style::default().fg(Color::White));
            input_paragraph.render(input_area, buf);
        }

        // 5b. Compact image preview above the input (Ctrl+Shift+V pending attach).
        if has_pending_image {
            if let Some(pending) = &self.app.pending_image {
                // Status caption line (sits just above the preview rows).
                let caption = if lang == Language::Fr {
                    format!(
                        "🖼️ {}×{} · [ Entrée ] l'envoie · [ Ctrl + Shift + ⌫ ] retire",
                        pending.width, pending.height
                    )
                } else {
                    format!(
                        "🖼️ {}×{} · [ Enter ] sends it · [ Ctrl + Shift + ⌫ ] removes",
                        pending.width, pending.height
                    )
                };
                buf.set_string(
                    preview_area.x,
                    preview_sep_y,
                    &caption,
                    Style::default()
                        .fg(palette.accent_primary)
                        .add_modifier(Modifier::BOLD),
                );

                render_halfblock_preview(
                    &pending.rgba,
                    pending.width,
                    pending.height,
                    preview_area,
                    buf,
                );
            }
        }

        // 6. Return cursor position for native hardware cursor rendering
        if is_focused && input_area.width > 0 && input_area.height > 0 {
            let cursor_x = if self.app.chat_input.is_empty() {
                input_area.x
            } else {
                input_area.x + cursor_col.min(input_area.width.saturating_sub(1))
            };
            let cursor_y = if self.app.chat_input.is_empty() {
                input_area.y
            } else {
                input_area.y + cursor_row.saturating_sub(input_scroll)
            };

            if cursor_x < input_area.right() && cursor_y < input_area.bottom() {
                return Some((cursor_x, cursor_y));
            }
        }

        None
    }
}

impl<'a> Widget for ChatPanel<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.render_panel(area, buf);
    }
}

/// Composes the rendered lines of ONE System message (including its trailing
/// blank separator). Extracted verbatim from the former build-everything draw
/// loop so the render cache can fill misses per message.
fn compose_system_message(
    content: &str,
    palette: &crate::ui::theme::ThemePalette,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    for l in content.lines() {
        lines.push(Line::from(vec![Span::styled(
            l.to_string(),
            Style::default().fg(palette.text_dim),
        )]));
    }
    push_blank_line(&mut lines);
    lines
}

/// Composes the rendered lines of ONE User message (tool result / refusal /
/// command echo / plain prompt variants included, trailing blank separator).
fn compose_user_message(
    content: &str,
    panel_width: u16,
    lang: Language,
    palette: &crate::ui::theme::ThemePalette,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();

    if content.starts_with("[RÉSULTAT DE L'OUTIL POUR LA COMMANDE '") {
        let cmd_name = extract_tool_cmd_name(content);
        lines.push(Line::from(vec![
            Span::styled("💻 ", Style::default().fg(palette.warning)),
            Span::styled(
                cmd_name.to_string(),
                Style::default()
                    .fg(palette.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                "✓ Exécution silencieuse",
                Style::default().fg(palette.success),
            ),
        ]));
    } else if content.starts_with("[L'utilisateur a refusé l'exécution") {
        lines.push(Line::from(vec![
            Span::styled("⚠️ ", Style::default().fg(palette.warning)),
            Span::styled(
                if lang == Language::Fr {
                    "Exécution refusée par l'utilisateur"
                } else {
                    "Execution declined by user"
                },
                Style::default()
                    .fg(palette.text_dim)
                    .add_modifier(Modifier::ITALIC),
            ),
        ]));
    } else if content.starts_with("💻 ") {
        let cmd_text = content.strip_prefix("💻 ").unwrap_or(content).trim();
        let clean_cmd = cmd_text.trim_matches('`');
        for (l_idx, line) in clean_cmd.lines().enumerate() {
            if l_idx == 0 {
                lines.push(Line::from(vec![
                    Span::styled("💻 ", Style::default().fg(palette.warning)),
                    Span::styled(
                        line.to_string(),
                        Style::default()
                            .fg(palette.warning)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::raw("   "),
                    Span::styled(
                        line.to_string(),
                        Style::default()
                            .fg(palette.warning)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
        }
    } else {
        render_user_message_block(content, &mut lines, panel_width, palette);
    }

    push_blank_line(&mut lines);
    lines
}

/// Composes the rendered lines of ONE Assistant message (thought blocks, ghost
/// prefix reacting to live state, markdown/cards; trailing blank separator).
///
/// Uses no palette: this branch bakes literal DarkGray/Cyan colors only, which
/// is why theme switches never need to touch these cache entries' contents.
/// Cyan gradient shimmer for the "Deep thinking" label: a wave of light sweeps
/// across the wording as `frame` advances (one step per spinner tick), from
/// dim slate to bright cyan and back. Grouped into as few spans as possible.
fn deep_thinking_shimmer_spans(wording: &str, frame: usize) -> Vec<Span<'static>> {
    /// Dim → bright cyan ramp (index 0 = resting color).
    const RAMP: [Color; 6] = [
        Color::DarkGray,
        Color::Rgb(18, 68, 78),
        Color::Rgb(26, 105, 120),
        Color::Rgb(58, 165, 180),
        Color::Cyan,
        Color::LightCyan,
    ];
    /// Number of characters lit around the wave head.
    const WAVE_WIDTH: i32 = 8;

    let chars: Vec<char> = wording.chars().collect();
    let n = chars.len() as i32;
    // The wave enters from the left, sweeps through, exits right, pauses.
    let cycle = n + WAVE_WIDTH * 2;
    let head = (frame % cycle as usize) as i32 - WAVE_WIDTH;

    let shade = |d: i32| -> Color {
        // d = distance to the wave head: 0 → brightest, ≥ WAVE_WIDTH → resting.
        let steps = RAMP.len() as i32 - 1;
        let idx = steps - (d * steps / WAVE_WIDTH).clamp(0, steps);
        RAMP[idx as usize]
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cur = String::new();
    let mut cur_color: Option<Color> = None;
    for (i, ch) in chars.iter().enumerate() {
        let color = shade((head - i as i32).abs());
        if cur_color == Some(color) {
            cur.push(*ch);
        } else {
            if !cur.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut cur),
                    Style::default()
                        .fg(cur_color.unwrap_or(Color::DarkGray))
                        .add_modifier(Modifier::ITALIC),
                ));
            }
            cur.push(*ch);
            cur_color = Some(color);
        }
    }
    if !cur.is_empty() {
        spans.push(Span::styled(
            cur,
            Style::default()
                .fg(cur_color.unwrap_or(Color::DarkGray))
                .add_modifier(Modifier::ITALIC),
        ));
    }
    spans
}

/// Collapses multi-line reasoning into ONE visual line, keeping the END (most recent
/// thought) and truncating with a leading ellipsis when it exceeds `max_w` visual
/// columns. This is the single-line "Think · …" view requested by the user so the
/// streaming thought no longer floods the response area.
fn collapse_thought_to_single_line(text: &str, max_w: usize) -> String {
    // Only inspect the tail of text up to max_w * 4 bytes to avoid scanning / allocating huge strings
    let window = if text.len() > max_w.saturating_mul(4) {
        let start = text.len() - max_w * 4;
        crate::pty::char_safe_floor(text, start)
    } else {
        0
    };
    let tail_slice = &text[window..];
    let one_line: String = tail_slice.split_whitespace().collect::<Vec<_>>().join(" ");
    if str_visual_width(&one_line) <= max_w && window == 0 {
        return one_line;
    }

    // Walk from the END, accumulating glyphs until we just fit max_w - 1 (leaving
    // room for the leading "…"), then prepend the ellipsis.
    let mut tail_chars = Vec::with_capacity(max_w);
    let mut w = 0usize;
    for ch in one_line.chars().rev() {
        let cw = char_visual_width(ch);
        if w + cw + 1 > max_w {
            break;
        }
        tail_chars.push(ch);
        w += cw;
    }
    tail_chars.reverse();
    let tail: String = tail_chars.into_iter().collect();
    format!("…{}", tail)
}

/// Formats a duration as `m:ss` (e.g. `8m 29s`) for the "Deep diving..." reflection timer.
fn format_elapsed_min_sec(dur: std::time::Duration) -> String {
    let total = dur.as_secs();
    format!("{}m {:02}s", total / 60, total % 60)
}

#[allow(clippy::too_many_arguments)]
fn compose_assistant_message(
    content: &str,
    is_last: bool,
    is_generating: bool,
    has_pending_approval: bool,
    pending_command: Option<&str>,
    spinner_frame: usize,
    think_elapsed: Option<std::time::Duration>,
    panel_width: u16,
    thought_expanded: bool,
    lang: Language,
) -> Vec<Line<'static>> {
    let spinner_char = get_spinner_char(spinner_frame);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut card_counter: usize = 0;
    let parsed = extract_thought_block(content);

    let ghost_prefix = if is_generating && is_last {
        if has_pending_approval {
            "🧞 ".to_string()
        } else {
            format!("{} 🧞 ", spinner_char)
        }
    } else {
        "🧞 ".to_string()
    };

    let has_valid_thought = parsed
        .thought
        .as_ref()
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false);

    if has_valid_thought {
        let thought = parsed.thought.as_ref().unwrap();
        let marker = if thought_expanded { "▾" } else { "▸" };
        let label = if lang == Language::Fr {
            " 💭 Réflexion · "
        } else {
            " 💭 Think · "
        };
        // The marker is the click target (expand/collapse). Rendered as an action button [ ▾ ] / [ ▸ ].
        lines.push(Line::from(vec![
            Span::styled("[ ", Style::default().fg(Color::LightCyan)),
            Span::styled(
                marker,
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ]", Style::default().fg(Color::LightCyan)),
            Span::styled(
                label,
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD | Modifier::ITALIC),
            ),
        ]));

        if thought_expanded {
            // Full reasoning block (click [ ▾ ] to collapse back to one line).
            for l in thought.lines() {
                let trimmed = l.trim();
                if trimmed.starts_with("```") {
                    continue;
                }
                if l.is_empty() {
                    lines.push(Line::from(""));
                } else {
                    lines.push(Line::from(vec![Span::styled(
                        format!("  {}", l),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]));
                }
            }
        } else {
            // Single-line view: collapse whitespace and show only the END of the
            // reasoning, riding on the SAME visual row as the marker/label.
            let prefix_w = 5 + str_visual_width(label);
            let max_w = (panel_width as usize).saturating_sub(prefix_w + 2).max(10);
            let one_line = collapse_thought_to_single_line(thought, max_w);
            let style = Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC);
            if let Some(first) = lines.first_mut() {
                first.spans.push(Span::styled(one_line, style));
            }
        }
        push_blank_line(&mut lines);

        // While the model is STILL reasoning (no response tokens yet), keep the
        // animated "Deep thinking…" status line with the live reflection timer
        // right below the thought line (user request: « garder la ligne deep
        // thinking en dessous avec le timer pendant le déroulé du thinking »).
        if is_generating && is_last && !has_pending_approval && parsed.response.trim().is_empty() {
            let wording = "💭 Deep thinking…";
            let timer_suffix = think_elapsed
                .map(|e| format!(" {}", format_elapsed_min_sec(e)))
                .unwrap_or_default();
            let mut spans = deep_thinking_shimmer_spans(wording, spinner_frame);
            if !timer_suffix.is_empty() {
                spans.push(Span::styled(
                    timer_suffix,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            lines.push(Line::from(spans));
            push_blank_line(&mut lines);
        }

        if !parsed.response.is_empty() {
            render_markdown_blocks(
                &parsed.response,
                panel_width,
                lang,
                &mut lines,
                Some(&ghost_prefix),
                &mut card_counter,
                pending_command,
            );
        }
    } else if !parsed.response.is_empty() {
        render_markdown_blocks(
            &parsed.response,
            panel_width,
            lang,
            &mut lines,
            Some(&ghost_prefix),
            &mut card_counter,
            pending_command,
        );
    } else if is_generating && is_last && !has_pending_approval {
        // Long silent thinking phase (no tokens received yet): show the loader
        // with an explicit label and a cyan gradient shimmer sweeping the text,
        // so the user sees at a glance that the model is actively working. The
        // reflection timer rides on the SAME line, after the wording.
        let wording = " 💭 Deep thinking…";
        let timer_suffix = think_elapsed
            .map(|e| format!(" {}", format_elapsed_min_sec(e)))
            .unwrap_or_default();
        let mut spans = vec![Span::styled(
            ghost_prefix,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )];
        spans.extend(deep_thinking_shimmer_spans(wording, spinner_frame));
        if !timer_suffix.is_empty() {
            spans.push(Span::styled(
                timer_suffix,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(spans));
    }

    push_blank_line(&mut lines);
    lines
}

/// Dispatches one chat message to its role composer (pure; no App access).
#[allow(clippy::too_many_arguments)]
fn compose_single_message(
    role: &MessageRole,
    content: &str,
    panel_width: u16,
    is_last: bool,
    is_generating: bool,
    has_pending_approval: bool,
    pending_command: Option<&str>,
    spinner_frame: usize,
    think_elapsed: Option<std::time::Duration>,
    thought_expanded: bool,
    lang: Language,
    palette: &crate::ui::theme::ThemePalette,
) -> Vec<Line<'static>> {
    match role {
        MessageRole::System => compose_system_message(content, palette),
        MessageRole::User => compose_user_message(content, panel_width, lang, palette),
        MessageRole::Assistant => compose_assistant_message(
            content,
            is_last,
            is_generating,
            has_pending_approval,
            pending_command,
            spinner_frame,
            think_elapsed,
            panel_width,
            thought_expanded,
            lang,
        ),
    }
}

/// Composes the ⚡ permission-request card shown above the input while an
/// execution awaits consent (dynamic segment, never part of the cache).
fn compose_approval_card(command: &str, panel_width: u16, lang: Language) -> Vec<Line<'static>> {
    // The badge comes from the single source of truth (`safety::classify_command`):
    // ad-hoc substring heuristics used to label `kill -9` / `chmod` / systemctl
    // restarts as a green "Safe" exactly when the user had to consent.
    let (badge_text, badge_color) = match crate::agent::safety::classify_command(command) {
        crate::agent::safety::CommandRisk::Safe => ("Safe", Color::Green),
        crate::agent::safety::CommandRisk::Standard => ("Standard", Color::Yellow),
        // Elevated-but-benign (sudo cat / ls / certbot certificates…): violet so it
        // never masquerades as green-Safe nor as red-destructive.
        crate::agent::safety::CommandRisk::Sudo => ("Sudo", Color::LightMagenta),
        crate::agent::safety::CommandRisk::Risky => (
            if lang == Language::Fr {
                "Risqué"
            } else {
                "Risky"
            },
            Color::Red,
        ),
    };

    let req_title = if lang == Language::Fr {
        "DEMANDE D'AUTORISATION "
    } else {
        "PERMISSION "
    };

    // Calculate dimensions matching the full available width of the chat panel:
    let card_total_w = (panel_width as usize).max(64);
    let outer_inner_w = card_total_w.saturating_sub(2);
    let inner_code_w = outer_inner_w.saturating_sub(6);

    let outer_border_color = Color::Rgb(40, 56, 80);
    let inner_border_color = Color::Rgb(28, 42, 62);

    let mut lines: Vec<Line<'static>> = Vec::new();
    push_blank_line(&mut lines);

    // 1. Top border of outer card: ╭─...─╮
    lines.push(Line::from(vec![Span::styled(
        format!("╭{}╮", "─".repeat(outer_inner_w)),
        Style::default().fg(outer_border_color),
    )]));

    // 2. Header line inside outer card: │  ⚡ DEMANDE D'AUTORISATION  [ SAFE ]     │
    let title_str = req_title.to_string();
    let badge_upper = badge_text.to_uppercase();
    // "│  " (3) + "⚡ " (3 cols: 2 for ⚡ emoji in terminal + 1 for space) + title_str + "[ " (2) + badge_upper + " ]" (2) + "  │" (3) = 13 + title + badge
    let header_fixed_len = 13 + title_str.chars().count() + badge_upper.chars().count();
    let header_pad = card_total_w.saturating_sub(header_fixed_len);

    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            "⚡ ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            title_str,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("[ ", Style::default().fg(badge_color)),
        Span::styled(
            badge_upper,
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ]", Style::default().fg(badge_color)),
        Span::raw(" ".repeat(header_pad)),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 3. Subtle spacing row inside outer card: │                                  │
    lines.push(Line::from(vec![
        Span::styled("│", Style::default().fg(outer_border_color)),
        Span::raw(" ".repeat(outer_inner_w)),
        Span::styled("│", Style::default().fg(outer_border_color)),
    ]));

    // 4. Inner box top border: │  ╭─...─╮  │
    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            format!("╭{}╮", "─".repeat(inner_code_w)),
            Style::default().fg(inner_border_color),
        ),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 5. Code lines inside inner box: │  │  cmd  │  │
    for raw_line in command.lines() {
        if raw_line.is_empty() {
            let pad = " ".repeat(inner_code_w.saturating_sub(2));
            lines.push(Line::from(vec![
                Span::styled("│  ", Style::default().fg(outer_border_color)),
                Span::styled("│ ", Style::default().fg(inner_border_color)),
                Span::raw(pad),
                Span::styled(" │", Style::default().fg(inner_border_color)),
                Span::styled("  │", Style::default().fg(outer_border_color)),
            ]));
            continue;
        }

        let chars: Vec<char> = raw_line.chars().collect();
        let max_chunk_w = inner_code_w.saturating_sub(2).max(1);
        for chunk in chars.chunks(max_chunk_w) {
            let chunk_str: String = chunk.iter().collect();
            let pad_len = max_chunk_w.saturating_sub(chunk.len());
            let pad = " ".repeat(pad_len);

            lines.push(Line::from(vec![
                Span::styled("│  ", Style::default().fg(outer_border_color)),
                Span::styled("│ ", Style::default().fg(inner_border_color)),
                Span::styled(
                    chunk_str,
                    Style::default()
                        .fg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(pad),
                Span::styled(" │", Style::default().fg(inner_border_color)),
                Span::styled("  │", Style::default().fg(outer_border_color)),
            ]));
        }
    }

    // 6. Inner box bottom border: │  ╰─...─╯  │
    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            format!("╰{}╯", "─".repeat(inner_code_w)),
            Style::default().fg(inner_border_color),
        ),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 7. Subtle spacing row inside outer card: │                                  │
    lines.push(Line::from(vec![
        Span::styled("│", Style::default().fg(outer_border_color)),
        Span::raw(" ".repeat(outer_inner_w)),
        Span::styled("│", Style::default().fg(outer_border_color)),
    ]));

    // 8. Footer line inside outer card
    let approve_label = if lang == Language::Fr {
        " Autoriser"
    } else {
        " Approve"
    };
    let decline_label = if lang == Language::Fr {
        " Refuser"
    } else {
        " Decline"
    };

    let enter_len = 9; // "[ Enter ]"
    let esc_len = 7; // "[ Esc ]"
    let sep_len = 5; // "  ·  "
    let footer_fixed_len = 3
        + enter_len
        + approve_label.chars().count()
        + sep_len
        + esc_len
        + decline_label.chars().count()
        + 3;
    let footer_gap = card_total_w.saturating_sub(footer_fixed_len);

    let mut footer_spans = vec![Span::styled("│  ", Style::default().fg(outer_border_color))];
    footer_spans.extend(key_pill("Enter", Color::Green));
    footer_spans.push(Span::styled(
        approve_label,
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
    ));
    footer_spans.push(Span::styled("  ·  ", Style::default().fg(Color::DarkGray)));
    footer_spans.extend(key_pill("Esc", Color::Red));
    footer_spans.push(Span::styled(
        decline_label,
        Style::default().fg(Color::White),
    ));
    footer_spans.push(Span::raw(" ".repeat(footer_gap)));
    footer_spans.push(Span::styled("  │", Style::default().fg(outer_border_color)));

    lines.push(Line::from(footer_spans));

    // 9. Bottom border of outer card: ╰─...─╯
    lines.push(Line::from(vec![Span::styled(
        format!("╰{}╯", "─".repeat(outer_inner_w)),
        Style::default().fg(outer_border_color),
    )]));

    push_blank_line(&mut lines);
    lines
}

/// Renders markdown response text and turns ```bash ... ``` code blocks into interactive Command Proposals.
/// `suppress_command`: when a tool consent is pending for this exact command, the matching
/// fence is demoted to an inert snippet — the approval card right below it stays the single
/// actionable surface (Alt+N on the duplicate would even bypass the pending authorization).
fn render_markdown_blocks(
    text: &str,
    panel_width: u16,
    lang: Language,
    lines: &mut Vec<Line<'static>>,
    mut leading_prefix: Option<&str>,
    card_counter: &mut usize,
    suppress_command: Option<&str>,
) {
    let total_cards = {
        let mut count = 0usize;
        let mut rem = text;
        while let Some((_, tag, code_rest)) = crate::app::find_opening_code_fence(rem) {
            if let Some(end_idx) = crate::app::find_closing_code_fence(code_rest) {
                let code_content = code_rest[..end_idx].trim();
                if crate::app::is_executable_command_block(tag, code_content) {
                    let is_dup = suppress_command
                        .map(|pending| pending.trim() == code_content.trim())
                        .unwrap_or(false);
                    if !is_dup {
                        count += 1;
                    }
                }
                let after = &code_rest[end_idx + 3..];
                rem = after
                    .strip_prefix('\n')
                    .or_else(|| after.strip_prefix("\r\n"))
                    .unwrap_or(after);
            } else {
                break;
            }
        }
        count
    };

    let repaired = crate::app::repair_prematurely_closed_code_blocks(text);
    let mut remaining = repaired.as_str();

    while let Some((start_idx, fence_tag, code_rest)) =
        crate::app::find_opening_code_fence(remaining)
    {
        let text_before = &remaining[..start_idx];
        if !text_before.trim().is_empty() {
            render_text_lines(text_before, panel_width, lines, leading_prefix.take());
            push_blank_line(lines);
        }

        if let Some(end_idx) = crate::app::find_closing_code_fence(code_rest) {
            let code_content = code_rest[..end_idx].trim();
            if fence_tag.starts_with("tool:") {
                // Internal tool call block: skip rendering
            } else if fence_tag == "output" || fence_tag == "result" {
                render_tool_output_box(code_content, panel_width, lang, lines);
            } else if crate::app::is_executable_command_block(fence_tag, code_content) {
                *card_counter += 1;
                let is_pending_dup = suppress_command
                    .map(|pending| pending.trim() == code_content.trim())
                    .unwrap_or(false);
                if is_pending_dup {
                    // The same command is awaiting consent in the approval card
                    // right below: keep the code visible but demote it to an inert
                    // snippet so the command has exactly ONE actionable surface.
                    render_code_snippet_box(code_content, fence_tag, panel_width, None, lines);
                } else {
                    render_command_card(
                        *card_counter,
                        total_cards,
                        code_content,
                        fence_tag,
                        panel_width,
                        lang,
                        lines,
                    );
                }
            } else {
                render_code_snippet_box(code_content, fence_tag, panel_width, Some(lang), lines);
            }
            let after_close = &code_rest[end_idx + 3..];
            remaining = after_close
                .strip_prefix('\n')
                .or_else(|| after_close.strip_prefix("\r\n"))
                .unwrap_or(after_close);
        } else {
            // Streaming inside open code block (still incomplete):
            // Render as code snippet box while streaming; only promote to interactive Command Card (with Alt 1) once the block is closed!
            let code_content = code_rest.trim();
            if fence_tag.starts_with("tool:") {
                // Internal tool call block: skip rendering while streaming
            } else if fence_tag == "output" || fence_tag == "result" {
                render_tool_output_box(code_content, panel_width, lang, lines);
            } else {
                render_code_snippet_box(code_content, fence_tag, panel_width, None, lines);
            }
            remaining = "";
            break;
        }
    }

    if !remaining.trim().is_empty() {
        render_text_lines(remaining, panel_width, lines, leading_prefix.take());
    }
}

/// Renders user messages with vertical accent bar ▌ on every line and themed background
fn render_user_message_block(
    content: &str,
    lines: &mut Vec<Line<'static>>,
    width: u16,
    palette: &crate::ui::ThemePalette,
) {
    let user_bg = palette.selection_bg;
    let bar_style = Style::default()
        .fg(palette.accent_primary)
        .bg(user_bg)
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().fg(palette.text_primary).bg(user_bg);

    let target_width = width as usize;
    let max_text_width = target_width.saturating_sub(2).max(1);

    for raw_line in content.lines() {
        if raw_line.trim().is_empty() {
            let pad_len = target_width.saturating_sub(2);
            lines.push(Line::from(vec![
                Span::styled("▌ ", bar_style),
                Span::styled(" ".repeat(pad_len), text_style),
            ]));
            continue;
        }

        let mut current_line = String::new();
        let mut current_width = 0;

        for word in raw_line.split_whitespace() {
            let word_w = word.chars().map(|c| c.width().unwrap_or(1)).sum::<usize>();

            // Hard-wrap a single over-wide token (URL / hash) so it can't overflow the panel.
            if word_w > max_text_width {
                if current_width > 0 {
                    let pad_len = target_width.saturating_sub(2 + current_width);
                    let mut spans = vec![Span::styled("▌ ", bar_style)];
                    spans.extend(parse_inline_spans(&current_line, text_style));
                    if pad_len > 0 {
                        spans.push(Span::styled(" ".repeat(pad_len), text_style));
                    }
                    lines.push(Line::from(spans));
                    current_line.clear();
                    current_width = 0;
                }
                for chunk in wrap_wide_word(word, max_text_width) {
                    let chunk_w = chunk.chars().map(|c| c.width().unwrap_or(1)).sum::<usize>();
                    let pad_len = target_width.saturating_sub(2 + chunk_w);
                    let mut spans = vec![Span::styled("▌ ", bar_style)];
                    spans.extend(parse_inline_spans(&chunk, text_style));
                    if pad_len > 0 {
                        spans.push(Span::styled(" ".repeat(pad_len), text_style));
                    }
                    lines.push(Line::from(spans));
                }
                continue;
            }

            if current_width == 0 {
                current_line.push_str(word);
                current_width = word_w;
            } else if current_width + 1 + word_w <= max_text_width {
                current_line.push(' ');
                current_line.push_str(word);
                current_width += 1 + word_w;
            } else {
                let pad_len = target_width.saturating_sub(2 + current_width);
                let mut spans = vec![Span::styled("▌ ", bar_style)];
                spans.extend(parse_inline_spans(&current_line, text_style));
                if pad_len > 0 {
                    spans.push(Span::styled(" ".repeat(pad_len), text_style));
                }
                lines.push(Line::from(spans));

                current_line = word.to_string();
                current_width = word_w;
            }
        }

        if !current_line.is_empty() {
            let pad_len = target_width.saturating_sub(2 + current_width);
            let mut spans = vec![Span::styled("▌ ", bar_style)];
            spans.extend(parse_inline_spans(&current_line, text_style));
            if pad_len > 0 {
                spans.push(Span::styled(" ".repeat(pad_len), text_style));
            }
            lines.push(Line::from(spans));
        }
    }
}

/// Splits a single word into chunks no wider than `max_w` display columns.
fn wrap_wide_word(word: &str, max_w: usize) -> Vec<String> {
    if max_w == 0 {
        return vec![word.to_string()];
    }
    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for c in word.chars() {
        let cw = c.width().unwrap_or(0).max(1);
        if cur_w + cw > max_w && !cur.is_empty() {
            chunks.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(c);
        cur_w += cw;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// Determines whether a message is an actual user prompt (ignoring internal tool outputs,
/// PTY capture results, and rejection notices).
fn is_pinnable_user_prompt(msg: &crate::app::ChatMessage) -> bool {
    if msg.role != MessageRole::User {
        return false;
    }
    let trimmed = msg.content.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Filter out internal tool outputs, execution captures, MCP/web outputs, and decline notices
    if trimmed.starts_with("[RÉSULTAT")
        || trimmed.starts_with("[L'utilisateur")
        || trimmed.starts_with("[FIN ")
        || trimmed.starts_with("[Analysez")
        || trimmed.starts_with("[TOOL")
        || (trimmed.starts_with('[') && trimmed.contains("RÉSULTAT"))
    {
        return false;
    }
    true
}

/// Renders the 1-row pinned prompt bar fixed at the top of the chat area when scrolling.
fn render_pinned_prompt(
    msg: &crate::app::ChatMessage,
    area: Rect,
    buf: &mut Buffer,
    lang: Language,
    palette: &crate::ui::ThemePalette,
) {
    if area.height == 0 || area.width < 10 {
        return;
    }

    let is_cmd = msg.content.starts_with("💻 ");
    let (icon, prefix_label) = if is_cmd {
        ("💻 ", lang.t(I18nKey::ChatPinnedCommandPrefix))
    } else {
        ("📌 ", lang.t(I18nKey::ChatPinnedPromptPrefix))
    };

    let raw_text = if is_cmd {
        msg.content
            .strip_prefix("💻 ")
            .unwrap_or(&msg.content)
            .trim()
            .trim_matches('`')
    } else {
        &msg.content
    };

    // Compact multiline prompt to single line with clean connector
    let compact_text: String = raw_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ↵ ");

    let total_width = area.width as usize;
    let bg_color = palette.selection_bg;

    // Up badge on the right: [↑]
    let up_badge = " [↑] ";
    let up_badge_w = str_visual_width(up_badge);

    let prefix_str = format!("{} : ", prefix_label);
    let icon_w = str_visual_width(icon);
    let prefix_w = str_visual_width(&prefix_str);

    let reserved = icon_w + prefix_w + up_badge_w;
    let max_text_w = total_width.saturating_sub(reserved);

    let display_text = if str_visual_width(&compact_text) > max_text_w {
        let mut truncated = String::new();
        let mut cur_w = 0;
        for c in compact_text.chars() {
            let cw = c.width().unwrap_or(0).max(1);
            if cur_w + cw + 1 > max_text_w {
                truncated.push('…');
                break;
            }
            truncated.push(c);
            cur_w += cw;
        }
        truncated
    } else {
        compact_text
    };

    let text_w = str_visual_width(&display_text);
    let used_w = icon_w + prefix_w + text_w + up_badge_w;
    let fill_spaces = total_width.saturating_sub(used_w);

    let mut spans = Vec::new();
    // 1. Icon & Prefix
    spans.push(Span::styled(
        icon,
        Style::default()
            .fg(palette.accent_primary)
            .bg(bg_color)
            .add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        prefix_str,
        Style::default()
            .fg(palette.accent_primary)
            .bg(bg_color)
            .add_modifier(Modifier::BOLD),
    ));

    // 2. Prompt Text
    spans.push(Span::styled(
        display_text,
        Style::default()
            .fg(palette.text_primary)
            .bg(bg_color),
    ));

    // 3. Middle fill
    if fill_spaces > 0 {
        spans.push(Span::styled(
            " ".repeat(fill_spaces),
            Style::default().bg(bg_color),
        ));
    }

    // 4. [↑] Hint badge
    spans.push(Span::styled(
        up_badge,
        Style::default()
            .fg(palette.accent_secondary)
            .bg(bg_color)
            .add_modifier(Modifier::BOLD),
    ));

    let line = Line::from(spans);
    buf.set_line(area.x, area.y, &line, area.width);
}


/// Renders a sequence of markdown lines with automatic grouping of markdown tables
fn render_text_lines(
    text: &str,
    panel_width: u16,
    lines: &mut Vec<Line<'static>>,
    mut leading_prefix: Option<&str>,
) {
    let mut current_table_lines: Vec<&str> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();

        // Check if line looks like a table row (starts and contains pipe '|')
        if (trimmed.starts_with('|')
            || trimmed.starts_with("├─")
            || trimmed.starts_with("┌─")
            || trimmed.starts_with("└─"))
            && trimmed.contains('|')
        {
            current_table_lines.push(line);
            continue;
        }

        // Flush any accumulated table lines
        if !current_table_lines.is_empty() {
            render_table_block(&current_table_lines, panel_width, lines);
            current_table_lines.clear();
        }

        if trimmed.is_empty() {
            push_blank_line(lines);
            continue;
        }

        // Section separator: --- or ***
        if (trimmed.starts_with("---") || trimmed.starts_with("***"))
            && trimmed.chars().all(|c| c == '-' || c == '*' || c == ' ')
        {
            lines.push(Line::from(vec![Span::styled(
                "  ──────────────────────────────────────────",
                Style::default().fg(Color::DarkGray),
            )]));
            push_blank_line(lines);
            continue;
        }

        // Regular line
        let p_span = leading_prefix.take().map(|p| {
            Span::styled(
                p.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        });
        render_markdown_line(line, p_span, lines);
    }

    if !current_table_lines.is_empty() {
        render_table_block(&current_table_lines, panel_width, lines);
    }
}

/// Renders a markdown table with beautiful borders, cyan headers, full width expansion,
/// and clean multiline word-wrapping so cells are never truncated.
fn render_table_block(raw_table_lines: &[&str], panel_width: u16, lines: &mut Vec<Line<'static>>) {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut has_separator = false;

    for line in raw_table_lines {
        let trimmed = line.trim();
        if trimmed.starts_with('├') || trimmed.starts_with('┌') || trimmed.starts_with('└') {
            continue;
        }
        let inner = trimmed.trim_start_matches('|').trim_end_matches('|');
        if inner
            .chars()
            .all(|c| c == '-' || c == '|' || c == ':' || c == ' ')
        {
            has_separator = true;
            continue;
        }
        let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_string()).collect();
        if !cells.is_empty() {
            rows.push(cells);
        }
    }

    if rows.is_empty() {
        return;
    }

    let num_cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if num_cols == 0 {
        return;
    }

    // Normalize rows to all have num_cols
    for row in &mut rows {
        while row.len() < num_cols {
            row.push(String::new());
        }
    }

    // Overhead for borders: "│ " (2) + " │" (2) + (num_cols - 1) * " │ " (3)
    let border_overhead = 4 + if num_cols > 1 { (num_cols - 1) * 3 } else { 0 };

    // Available content width: leave 2 chars margin for padding
    let target_total_w = (panel_width as usize)
        .saturating_sub(2)
        .max(num_cols * 6 + border_overhead);
    let content_budget = target_total_w.saturating_sub(border_overhead);

    // Measure natural width of each column (without artificial truncation)
    let mut natural_widths = vec![0usize; num_cols];
    let mut min_widths = vec![4usize; num_cols];

    for row in &rows {
        for (c, cell) in row.iter().enumerate() {
            let w = visual_cell_width(cell);
            natural_widths[c] = natural_widths[c].max(w);
            for word in cell.split_whitespace() {
                min_widths[c] = min_widths[c].max(visual_cell_width(word));
            }
        }
    }

    // Cap min_widths so an unusually long URL or string doesn't monopolize the table
    for w in &mut min_widths {
        *w = (*w).clamp(4, 30);
    }

    let total_natural: usize = natural_widths.iter().sum();
    let mut col_widths = vec![0usize; num_cols];

    if total_natural <= content_budget {
        // Table fits comfortably within content budget!
        // Expand wide columns to use the available panel width rather than leaving a tiny table.
        let extra = content_budget - total_natural;
        let wide_col_count = natural_widths.iter().filter(|&&w| w > 12).count();

        if extra > 0 && wide_col_count > 0 {
            let per_wide = extra / wide_col_count;
            let mut remainder = extra % wide_col_count;
            for c in 0..num_cols {
                if natural_widths[c] > 12 {
                    let bonus = per_wide
                        + if remainder > 0 {
                            remainder -= 1;
                            1
                        } else {
                            0
                        };
                    col_widths[c] = natural_widths[c] + bonus;
                } else {
                    col_widths[c] = natural_widths[c];
                }
            }
        } else if extra > 0 {
            // All columns are narrow: distribute extra evenly across all columns
            let per_col = extra / num_cols;
            let mut remainder = extra % num_cols;
            for c in 0..num_cols {
                let bonus = per_col
                    + if remainder > 0 {
                        remainder -= 1;
                        1
                    } else {
                        0
                    };
                col_widths[c] = natural_widths[c] + bonus;
            }
        } else {
            col_widths.copy_from_slice(&natural_widths);
        }
    } else {
        // Table exceeds content budget: shrink wide columns while respecting min_widths
        // Columns <= 12 chars keep their natural width if possible.
        let mut remaining_budget = content_budget;
        let mut flex_cols = Vec::new();

        for c in 0..num_cols {
            if natural_widths[c] <= 12 && remaining_budget >= natural_widths[c] {
                col_widths[c] = natural_widths[c];
                remaining_budget -= natural_widths[c];
            } else {
                flex_cols.push(c);
            }
        }

        if flex_cols.is_empty() {
            // Edge case: all columns were <= 12 but sum exceeded budget
            flex_cols = (0..num_cols).collect();
            remaining_budget = content_budget;
        }

        let flex_natural_sum: usize = flex_cols.iter().map(|&c| natural_widths[c]).sum();
        let flex_count = flex_cols.len();

        let mut assigned = 0;
        for (i, &c) in flex_cols.iter().enumerate() {
            let share = (natural_widths[c] * remaining_budget)
                .checked_div(flex_natural_sum)
                .unwrap_or(remaining_budget / flex_count);
            let w = share.max(min_widths[c]).max(4);
            if i + 1 == flex_count {
                col_widths[c] = remaining_budget.saturating_sub(assigned).max(w);
            } else {
                col_widths[c] = w;
                assigned += w;
            }
        }
    }

    push_blank_line(lines);
    let border_style = Style::default().fg(Color::DarkGray);

    for (row_idx, row) in rows.iter().enumerate() {
        let is_header = has_separator && row_idx == 0;
        let cell_style = if is_header {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };

        // Wrap each cell's text into lines fitting col_widths[c]
        let mut wrapped_cells: Vec<Vec<String>> = Vec::with_capacity(num_cols);
        for (c, cell) in row.iter().enumerate() {
            let w = col_widths[c].max(1);
            wrapped_cells.push(wrap_cell_text(cell, w));
        }

        let row_height = wrapped_cells
            .iter()
            .map(|lines| lines.len())
            .max()
            .unwrap_or(1);

        for line_idx in 0..row_height {
            let mut spans = Vec::new();
            spans.push(Span::styled("│ ", border_style));

            for col_idx in 0..num_cols {
                let col_w = col_widths[col_idx];
                let cell_line_text = wrapped_cells[col_idx]
                    .get(line_idx)
                    .map(|s| s.as_str())
                    .unwrap_or("");

                let cell_spans = parse_inline_spans(cell_line_text, cell_style);
                let rendered_w: usize =
                    cell_spans.iter().map(|s| str_visual_width(&s.content)).sum();
                let pad_right = col_w.saturating_sub(rendered_w);

                spans.extend(cell_spans);
                if pad_right > 0 {
                    spans.push(Span::raw(" ".repeat(pad_right)));
                }

                if col_idx + 1 < num_cols {
                    spans.push(Span::styled(" │ ", border_style));
                } else {
                    spans.push(Span::styled(" │", border_style));
                }
            }

            lines.push(Line::from(spans));
        }

        if is_header {
            let mut sep_spans = Vec::new();
            sep_spans.push(Span::styled("├─", border_style));
            for (col_idx, &w) in col_widths.iter().enumerate() {
                sep_spans.push(Span::styled("─".repeat(w), border_style));
                if col_idx + 1 < num_cols {
                    sep_spans.push(Span::styled("─┼─", border_style));
                } else {
                    sep_spans.push(Span::styled("─┤", border_style));
                }
            }
            lines.push(Line::from(sep_spans));
        }
    }

    push_blank_line(lines);
}

fn wrap_cell_text(text: &str, max_w: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return vec![String::new()];
    }

    if visual_cell_width(trimmed) <= max_w {
        return vec![trimmed.to_string()];
    }

    let mut result = Vec::new();
    let mut cur_line = String::new();
    let mut cur_w = 0usize;

    for word in trimmed.split_whitespace() {
        let word_w = visual_cell_width(word);
        if word_w > max_w {
            if !cur_line.is_empty() {
                result.push(std::mem::take(&mut cur_line));
                cur_w = 0;
            }
            for chunk in wrap_wide_word(word, max_w) {
                result.push(chunk);
                cur_w = 0;
            }
            continue;
        }

        if cur_line.is_empty() {
            cur_line.push_str(word);
            cur_w = word_w;
        } else if cur_w + 1 + word_w <= max_w {
            cur_line.push(' ');
            cur_line.push_str(word);
            cur_w += 1 + word_w;
        } else {
            result.push(std::mem::take(&mut cur_line));
            cur_line.push_str(word);
            cur_w = word_w;
        }
    }

    if !cur_line.is_empty() {
        result.push(cur_line);
    }

    if result.is_empty() {
        vec![String::new()]
    } else {
        result
    }
}

fn visual_cell_width(cell: &str) -> usize {
    let clean = strip_inline_markdown(cell);
    str_visual_width(&clean)
}

fn strip_inline_markdown(text: &str) -> String {
    text.replace("**", "").replace(['`', '*'], "")
}

/// Parses inline markdown syntax (**bold**, `code`, *italic*) into styled Ratatui Spans
fn parse_inline_spans(mut text: &str, base_style: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();

    while !text.is_empty() {
        let next_bold = text.find("**");
        let next_code = text.find('`');
        let next_italic = text.find('*');

        let mut min_idx = None;
        let mut delim_type = "";

        if let Some(idx) = next_bold {
            min_idx = Some(idx);
            delim_type = "**";
        }
        if let Some(idx) = next_code {
            if min_idx.is_none_or(|m| idx < m) {
                min_idx = Some(idx);
                delim_type = "`";
            }
        }
        if let Some(idx) = next_italic {
            if (delim_type != "**" || min_idx != Some(idx)) && min_idx.is_none_or(|m| idx < m) {
                min_idx = Some(idx);
                delim_type = "*";
            }
        }

        if let Some(start_idx) = min_idx {
            if start_idx > 0 {
                spans.push(Span::styled(text[..start_idx].to_string(), base_style));
            }

            let after_delim = &text[start_idx + delim_type.len()..];

            if delim_type == "**" {
                if let Some(end_idx) = after_delim.find("**") {
                    let content = &after_delim[..end_idx];
                    spans.push(Span::styled(
                        content.to_string(),
                        base_style.fg(Color::White).add_modifier(Modifier::BOLD),
                    ));
                    text = &after_delim[end_idx + 2..];
                    continue;
                }
            } else if delim_type == "`" {
                if let Some(end_idx) = after_delim.find('`') {
                    let content = &after_delim[..end_idx];
                    spans.push(Span::styled(
                        content.to_string(),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ));
                    text = &after_delim[end_idx + 1..];
                    continue;
                }
            } else if delim_type == "*" {
                if let Some(end_idx) = after_delim.find('*') {
                    let content = &after_delim[..end_idx];
                    spans.push(Span::styled(
                        content.to_string(),
                        base_style.fg(Color::Gray).add_modifier(Modifier::ITALIC),
                    ));
                    text = &after_delim[end_idx + 1..];
                    continue;
                }
            }

            spans.push(Span::styled(
                text[start_idx..start_idx + delim_type.len()].to_string(),
                base_style,
            ));
            text = after_delim;
        } else {
            spans.push(Span::styled(text.to_string(), base_style));
            break;
        }
    }

    spans
}

/// Renders a single markdown text line with headers, bullets, and inline styles without raw markdown tags
fn render_markdown_line(
    raw_line: &str,
    leading_prefix: Option<Span<'static>>,
    lines: &mut Vec<Line<'static>>,
) {
    let trimmed = raw_line.trim_start();
    let base_style = Style::default().fg(Color::White);

    // Strips ######, #####, ####, ###, ##, # and renders formatted heading without literal markdown hashes
    if let Some(rest) = trimmed
        .strip_prefix("###### ")
        .or_else(|| trimmed.strip_prefix("######"))
    {
        push_blank_line(lines);
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.extend(parse_inline_spans(
            rest.trim_start(),
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::ITALIC),
        ));
        lines.push(Line::from(spans));
        return;
    } else if let Some(rest) = trimmed
        .strip_prefix("##### ")
        .or_else(|| trimmed.strip_prefix("#####"))
    {
        push_blank_line(lines);
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.extend(parse_inline_spans(
            rest.trim_start(),
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD | Modifier::ITALIC),
        ));
        lines.push(Line::from(spans));
        return;
    } else if let Some(rest) = trimmed
        .strip_prefix("#### ")
        .or_else(|| trimmed.strip_prefix("####"))
    {
        push_blank_line(lines);
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.extend(parse_inline_spans(
            rest.trim_start(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(spans));
        return;
    } else if let Some(rest) = trimmed
        .strip_prefix("### ")
        .or_else(|| trimmed.strip_prefix("###"))
    {
        push_blank_line(lines);
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.extend(parse_inline_spans(
            rest.trim_start(),
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(spans));
        return;
    } else if let Some(rest) = trimmed
        .strip_prefix("## ")
        .or_else(|| trimmed.strip_prefix("##"))
    {
        push_blank_line(lines);
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.extend(parse_inline_spans(
            rest.trim_start(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ));
        lines.push(Line::from(spans));
        return;
    } else if let Some(rest) = trimmed
        .strip_prefix("# ")
        .or_else(|| trimmed.strip_prefix("#"))
    {
        push_blank_line(lines);
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.extend(parse_inline_spans(
            rest.trim_start(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ));
        lines.push(Line::from(spans));
        return;
    } else if let Some(rest) = trimmed.strip_prefix("💻 ") {
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.push(Span::styled("💻 ", Style::default().fg(Color::Yellow)));
        let clean_cmd = rest.trim().trim_matches('`');
        spans.push(Span::styled(
            clean_cmd.to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(spans));
        return;
    } else if let Some(rest) = trimmed.strip_prefix("🌐 ") {
        let mut spans = Vec::new();
        if let Some(p) = leading_prefix {
            spans.push(p);
        }
        spans.push(Span::styled("🌐 ", Style::default().fg(Color::Cyan)));
        let clean_text = rest.trim();
        spans.push(Span::styled(
            clean_text.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(spans));
        return;
    }

    let mut spans = Vec::new();
    if let Some(p) = leading_prefix {
        spans.push(p);
    }

    if let Some(rest) = trimmed.strip_prefix("- ") {
        spans.push(Span::styled(
            "• ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        spans.extend(parse_inline_spans(rest, base_style));
    } else if let Some(rest) = trimmed.strip_prefix("* ") {
        spans.push(Span::styled(
            "• ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        spans.extend(parse_inline_spans(rest, base_style));
    } else {
        let is_numbered = trimmed.len() >= 3
            && trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
            && trimmed.chars().nth(1) == Some('.')
            && trimmed.chars().nth(2) == Some(' ');

        if is_numbered {
            let num_prefix = &trimmed[..3];
            let rest = &trimmed[3..];
            spans.push(Span::styled(
                num_prefix.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.extend(parse_inline_spans(rest, base_style));
        } else if trimmed.starts_with('|')
            && trimmed
                .chars()
                .all(|c| c == '|' || c == '-' || c == ':' || c == ' ')
        {
            // Markdown table separator row
            spans.push(Span::styled(
                raw_line.to_string(),
                Style::default().fg(Color::DarkGray),
            ));
        } else {
            spans.extend(parse_inline_spans(raw_line, base_style));
        }
    }

    lines.push(Line::from(spans));
}

struct FramedSnippetHeader<'a> {
    icon: &'a str,
    title: &'a str,
    tag: &'a str,
    icon_color: Color,
    title_color: Color,
    badge_color: Color,
}

/// Renders passive code snippets or tool output in a modern rounded framed box matching the command card style
fn render_framed_snippet_box(
    header: FramedSnippetHeader,
    content: &str,
    panel_width: u16,
    lang: Option<Language>,
    lines: &mut Vec<Line<'static>>,
) {
    if content.is_empty() {
        return;
    }

    let card_total_w = (panel_width as usize).max(40);
    let outer_inner_w = card_total_w.saturating_sub(2);
    let inner_code_w = outer_inner_w.saturating_sub(6);

    let outer_border_color = Color::Rgb(40, 56, 80);
    let inner_border_color = Color::Rgb(28, 42, 62);

    push_blank_line(lines);

    // 1. Top border of outer card: ╭─...─╮
    lines.push(Line::from(vec![Span::styled(
        format!("╭{}╮", "─".repeat(outer_inner_w)),
        Style::default().fg(outer_border_color),
    )]));

    // 2. Header line inside outer card
    let badge_upper = header.tag.to_uppercase();
    let icon_w = str_visual_width(header.icon);
    let title_w = str_visual_width(header.title);
    let has_badge = !header.tag.is_empty();
    let badge_part_w = if has_badge {
        4 + badge_upper.chars().count()
    } else {
        0
    };
    let header_fixed_len = 3 + icon_w + 1 + title_w + badge_part_w + 3;
    let header_pad = card_total_w.saturating_sub(header_fixed_len);

    let mut header_spans = vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            header.icon.to_string(),
            Style::default()
                .fg(header.icon_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            header.title.to_string(),
            Style::default()
                .fg(header.title_color)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if has_badge {
        header_spans.push(Span::styled("[ ", Style::default().fg(header.badge_color)));
        header_spans.push(Span::styled(
            badge_upper,
            Style::default()
                .fg(header.badge_color)
                .add_modifier(Modifier::BOLD),
        ));
        header_spans.push(Span::styled(" ]", Style::default().fg(header.badge_color)));
    }
    header_spans.push(Span::raw(" ".repeat(header_pad)));
    header_spans.push(Span::styled("  │", Style::default().fg(outer_border_color)));
    lines.push(Line::from(header_spans));

    // 3. Subtle spacing row inside outer card: │                                  │
    lines.push(Line::from(vec![
        Span::styled("│", Style::default().fg(outer_border_color)),
        Span::raw(" ".repeat(outer_inner_w)),
        Span::styled("│", Style::default().fg(outer_border_color)),
    ]));

    // 4. Inner box top border: │  ╭─...─╮  │
    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            format!("╭{}╮", "─".repeat(inner_code_w)),
            Style::default().fg(inner_border_color),
        ),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 5. Code lines inside inner box: │  │  cmd  │  │
    for raw_line in content.lines() {
        if raw_line.is_empty() {
            let pad = " ".repeat(inner_code_w.saturating_sub(2));
            lines.push(Line::from(vec![
                Span::styled("│  ", Style::default().fg(outer_border_color)),
                Span::styled("│ ", Style::default().fg(inner_border_color)),
                Span::raw(pad),
                Span::styled(" │", Style::default().fg(inner_border_color)),
                Span::styled("  │", Style::default().fg(outer_border_color)),
            ]));
            continue;
        }

        let chars: Vec<char> = raw_line.chars().collect();
        let max_chunk_w = inner_code_w.saturating_sub(2);
        for chunk in chars.chunks(max_chunk_w.max(1)) {
            let chunk_str: String = chunk.iter().collect();
            let pad_len = max_chunk_w.saturating_sub(chunk.len());
            let pad = " ".repeat(pad_len);

            lines.push(Line::from(vec![
                Span::styled("│  ", Style::default().fg(outer_border_color)),
                Span::styled("│ ", Style::default().fg(inner_border_color)),
                Span::styled(
                    chunk_str,
                    Style::default()
                        .fg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(pad),
                Span::styled(" │", Style::default().fg(inner_border_color)),
                Span::styled("  │", Style::default().fg(outer_border_color)),
            ]));
        }
    }

    // 6. Inner box bottom border: │  ╰─...─╯  │
    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            format!("╰{}╯", "─".repeat(inner_code_w)),
            Style::default().fg(inner_border_color),
        ),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 6.5 Footer action row inside outer card (e.g. [ Ctrl + Shift + C ] Copier le code)
    if let Some(lang) = lang {
        let btn_border_color = Color::Rgb(60, 120, 180);
        let key_text = "Ctrl + Shift + C";
        let usable_w = card_total_w.saturating_sub(6);
        let label_text = if usable_w >= 38 {
            lang.t(I18nKey::CodeSnippetActionCopy)
        } else {
            lang.t(I18nKey::CommandCardActionCopy)
        };

        let btn_w = 2 + key_text.chars().count() + 3 + label_text.chars().count();
        let gap = usable_w.saturating_sub(btn_w);

        lines.push(Line::from(vec![
            Span::styled("│  ", Style::default().fg(outer_border_color)),
            Span::raw(" ".repeat(gap)),
            Span::styled("[ ", Style::default().fg(btn_border_color)),
            Span::styled(
                key_text,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ] ", Style::default().fg(btn_border_color)),
            Span::styled(
                label_text,
                Style::default().fg(Color::Rgb(180, 220, 255)),
            ),
            Span::styled("  │", Style::default().fg(outer_border_color)),
        ]));
    }

    // 7. Bottom border of outer card: ╰─...─╯
    lines.push(Line::from(vec![Span::styled(
        format!("╰{}╯", "─".repeat(outer_inner_w)),
        Style::default().fg(outer_border_color),
    )]));

    push_blank_line(lines);
}

/// Renders terminal output in a clean rounded framed box matching the command card style
fn render_tool_output_box(
    output: &str,
    panel_width: u16,
    lang: Language,
    lines: &mut Vec<Line<'static>>,
) {
    let title = if lang == Language::Fr {
        "SORTIE "
    } else {
        "OUTPUT "
    };
    render_framed_snippet_box(
        FramedSnippetHeader {
            icon: "⚙",
            title,
            tag: "STDOUT",
            icon_color: Color::Cyan,
            title_color: Color::Cyan,
            badge_color: Color::DarkGray,
        },
        output,
        panel_width,
        None,
        lines,
    );
}

/// Renders passive code snippets, logs, or process trees in a clean rounded framed box
fn render_code_snippet_box(
    code: &str,
    tag: &str,
    panel_width: u16,
    lang: Option<Language>,
    lines: &mut Vec<Line<'static>>,
) {
    let clean_tag = if tag.trim().is_empty()
        || matches!(
            tag.to_lowercase().as_str(),
            "text" | "txt" | "output" | "result" | "log" | "logs" | "tree"
        ) {
        ""
    } else {
        tag.trim()
    };
    render_framed_snippet_box(
        FramedSnippetHeader {
            icon: "📄",
            title: "CODE ",
            tag: clean_tag,
            icon_color: Color::Cyan,
            title_color: Color::White,
            badge_color: Color::Cyan,
        },
        code,
        panel_width,
        lang,
        lines,
    );
}

/// Renders a command proposal with modern rounded boxed presentation and action pill matching Screenshot 2
fn render_command_card(
    card_idx: usize,
    total_cards: usize,
    cmd: &str,
    _tag: &str,
    panel_width: u16,
    lang: Language,
    lines: &mut Vec<Line<'static>>,
) {
    if cmd.is_empty() {
        return;
    }

    let risk = crate::agent::safety::classify_command(cmd);
    let (badge_text, badge_color) = match risk {
        crate::agent::safety::CommandRisk::Safe => ("Safe", Color::Green),
        crate::agent::safety::CommandRisk::Standard => ("Standard", Color::Yellow),
        // Violet for elevated-but-benign, consistent with the permission card badge.
        crate::agent::safety::CommandRisk::Sudo => ("Sudo", Color::LightMagenta),
        crate::agent::safety::CommandRisk::Risky => (
            if lang == Language::Fr {
                "Risqué"
            } else {
                "Risky"
            },
            Color::Red,
        ),
    };

    // Calculate dimensions matching the full available width of the chat panel:
    let card_total_w = (panel_width as usize).max(64);
    let outer_inner_w = card_total_w.saturating_sub(2);
    let inner_code_w = outer_inner_w.saturating_sub(6);

    let outer_border_color = Color::Rgb(40, 56, 80);
    let inner_border_color = Color::Rgb(28, 42, 62);

    push_blank_line(lines);

    // 1. Top border of outer card: ╭─...─╮
    lines.push(Line::from(vec![Span::styled(
        format!("╭{}╮", "─".repeat(outer_inner_w)),
        Style::default().fg(outer_border_color),
    )]));

    // 2. Header line inside outer card: │  ⚡ COMMANDE #1  [ SAFE ]     │
    let title_str = format!("COMMANDE #{} ", card_idx);
    let badge_upper = badge_text.to_uppercase();
    // "│  " (3) + "⚡ " (3 cols: 2 for ⚡ emoji in terminal + 1 for space) + title_str + "[ " (2) + badge_upper + " ]" (2) + "  │" (3) = 13 + title + badge
    let header_fixed_len = 13 + title_str.chars().count() + badge_upper.chars().count();
    let header_pad = card_total_w.saturating_sub(header_fixed_len);

    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            "⚡ ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            title_str,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("[ ", Style::default().fg(badge_color)),
        Span::styled(
            badge_upper,
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ]", Style::default().fg(badge_color)),
        Span::raw(" ".repeat(header_pad)),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 3. Subtle spacing row inside outer card: │                                  │
    lines.push(Line::from(vec![
        Span::styled("│", Style::default().fg(outer_border_color)),
        Span::raw(" ".repeat(outer_inner_w)),
        Span::styled("│", Style::default().fg(outer_border_color)),
    ]));

    // 4. Inner box top border: │  ╭─...─╮  │
    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            format!("╭{}╮", "─".repeat(inner_code_w)),
            Style::default().fg(inner_border_color),
        ),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 5. Code lines inside inner box: │  │  cmd  │  │
    for raw_line in cmd.lines() {
        if raw_line.is_empty() {
            let pad = " ".repeat(inner_code_w.saturating_sub(2));
            lines.push(Line::from(vec![
                Span::styled("│  ", Style::default().fg(outer_border_color)),
                Span::styled("│ ", Style::default().fg(inner_border_color)),
                Span::raw(pad),
                Span::styled(" │", Style::default().fg(inner_border_color)),
                Span::styled("  │", Style::default().fg(outer_border_color)),
            ]));
            continue;
        }

        let chars: Vec<char> = raw_line.chars().collect();
        let max_chunk_w = inner_code_w.saturating_sub(2).max(1);
        for chunk in chars.chunks(max_chunk_w) {
            let chunk_str: String = chunk.iter().collect();
            let pad_len = max_chunk_w.saturating_sub(chunk.len());
            let pad = " ".repeat(pad_len);

            lines.push(Line::from(vec![
                Span::styled("│  ", Style::default().fg(outer_border_color)),
                Span::styled("│ ", Style::default().fg(inner_border_color)),
                Span::styled(
                    chunk_str,
                    Style::default()
                        .fg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(pad),
                Span::styled(" │", Style::default().fg(inner_border_color)),
                Span::styled("  │", Style::default().fg(outer_border_color)),
            ]));
        }
    }

    // 6. Inner box bottom border: │  ╰─...─╯  │
    lines.push(Line::from(vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
        Span::styled(
            format!("╰{}╯", "─".repeat(inner_code_w)),
            Style::default().fg(inner_border_color),
        ),
        Span::styled("  │", Style::default().fg(outer_border_color)),
    ]));

    // 7. Subtle spacing row inside outer card: │                                  │
    lines.push(Line::from(vec![
        Span::styled("│", Style::default().fg(outer_border_color)),
        Span::raw(" ".repeat(outer_inner_w)),
        Span::styled("│", Style::default().fg(outer_border_color)),
    ]));

    // 8. Footer line inside outer card:
    // │  Validation requise...   [ Alt + 1 ] Exécuter  ·  [ Alt + Shift + 1 ] Copier  │
    let hint_text = if lang == Language::Fr {
        "Validation requise avant exécution"
    } else {
        "Confirmation required before execution"
    };

    let exec_label = lang.t(I18nKey::CommandCardActionExecute);
    let copy_label = lang.t(I18nKey::CommandCardActionCopy);
    let exec_key = if total_cards <= 1 {
        lang.t(I18nKey::CommandCardKeySingleExecute).to_string()
    } else {
        format!("Alt + {}", card_idx)
    };
    let copy_key = format!("Alt + Shift + {}", card_idx);

    let exec_btn_color = Color::Rgb(180, 130, 30);
    let copy_btn_color = Color::Rgb(60, 120, 180);

    // Visual widths:
    // [ Alt + 1 ] Exécuter = 2 + exec_key.len + 3 + exec_label.len
    let exec_part_w = 2 + exec_key.chars().count() + 3 + exec_label.chars().count();
    let sep_w = 5; // "  ·  "
    let copy_part_w = 2 + copy_key.chars().count() + 3 + copy_label.chars().count();
    let buttons_w = exec_part_w + sep_w + copy_part_w;

    // Inner width available inside "│  " (3) ... "  │" (3):
    let usable_w = card_total_w.saturating_sub(6);

    let (show_hint, gap) = if usable_w >= hint_text.chars().count() + 2 + buttons_w {
        let g = usable_w.saturating_sub(hint_text.chars().count() + buttons_w);
        (true, g)
    } else {
        let g = usable_w.saturating_sub(buttons_w);
        (false, g)
    };

    let mut footer_spans = vec![
        Span::styled("│  ", Style::default().fg(outer_border_color)),
    ];

    if show_hint {
        footer_spans.push(Span::styled(hint_text, Style::default().fg(Color::DarkGray)));
    }
    footer_spans.push(Span::raw(" ".repeat(gap)));

    // Execute button: [ Alt + N ] Exécuter
    footer_spans.push(Span::styled("[ ", Style::default().fg(exec_btn_color)));
    footer_spans.push(Span::styled(
        exec_key,
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    ));
    footer_spans.push(Span::styled(" ] ", Style::default().fg(exec_btn_color)));
    footer_spans.push(Span::styled(
        exec_label,
        Style::default().fg(Color::Rgb(220, 200, 150)),
    ));

    // Separator
    footer_spans.push(Span::styled("  ·  ", Style::default().fg(Color::DarkGray)));

    // Copy button: [ Alt + Shift + N ] Copier
    footer_spans.push(Span::styled("[ ", Style::default().fg(copy_btn_color)));
    footer_spans.push(Span::styled(
        copy_key,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    footer_spans.push(Span::styled(" ] ", Style::default().fg(copy_btn_color)));
    footer_spans.push(Span::styled(
        copy_label,
        Style::default().fg(Color::Rgb(180, 220, 255)),
    ));

    footer_spans.push(Span::styled("  │", Style::default().fg(outer_border_color)));
    lines.push(Line::from(footer_spans));

    // 9. Bottom border of outer card: ╰─...─╯
    lines.push(Line::from(vec![Span::styled(
        format!("╰{}╯", "─".repeat(outer_inner_w)),
        Style::default().fg(outer_border_color),
    )]));

    push_blank_line(lines);
}

#[allow(dead_code)]
struct ParsedThought {
    thought: Option<String>,
    is_completed: bool,
    response: String,
}

/// Removes residual reasoning delimiters that leak into an already-extracted thought
/// block. Some reasoning models (GLM/Z.ai/DeepSeek) emit their own `<think>` marker in
/// the visible content on top of the wrapper Spiritty adds for `reasoning_content`,
/// producing `<think><think>…</think>…`. The extractor then captures `<think>…` —
/// the inner literal tag survives at the head of the thought. Stripping every known
/// reasoning marker leaves the real deliberation verbatim.
fn strip_residual_reasoning_tags(text: &str) -> String {
    const TAGS: &[&str] = &[
        crate::agent::tools::REASONING_OPEN,
        crate::agent::tools::REASONING_CLOSE,
        "<think>",
        "</think>",
        "<thought>",
        "</thought>",
        "</thunk>",
        "<thinking>",
        "</thinking>",
        "</thinking",
        "<reasoning>",
        "</reasoning>",
        "<reflection>",
        "</reflection>",
        "<plan>",
        "</plan>",
        "<thought_process>",
        "</thought_process>",
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let mut best_pos = None;
        let mut best_tag = "";
        for tag in TAGS {
            if let Some(pos) = rest.find(tag) {
                if best_pos.is_none_or(|bp| pos < bp) {
                    best_pos = Some(pos);
                    best_tag = tag;
                }
            }
        }
        match best_pos {
            Some(pos) => {
                out.push_str(&rest[..pos]);
                rest = &rest[pos + best_tag.len()..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    // Clean trailing partial tag if truncated at end (e.g. `</th`)
    let trimmed = out.trim();
    if let Some(stripped) = trimmed.strip_suffix("</th") {
        stripped.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Extracts <think>...</think>, <thought>...</thought>, or <reasoning>...</reasoning> reasoning blocks if present.
/// Supports typo variants (</thunk>, </thinking>) and direct transitions into tool invocations.
fn extract_thought_block(text: &str) -> ParsedThought {
    const OPEN_TAGS: &[&str] = &[
        "<think>",
        "<thought>",
        "<thinking>",
        "<reasoning>",
        "<reflection>",
        "<plan>",
        "<thought_process>",
    ];

    const CLOSE_TAGS: &[&str] = &[
        "</think>",
        "</thunk>",
        "</thought>",
        "</thinking>",
        "</thinking",
        "</reasoning>",
        "</reflection>",
        "</plan>",
        "</thought_process>",
    ];

    const TOOL_STARTS: &[&str] = &[
        "<｜｜DSML｜｜",
        "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}",
        "<|DSML|",
        "<|tool_calls|>",
        "<tool_call>",
        "<tool_calls>",
        "<invoke",
        "<command>",
        "<tool:run_command>",
        "<tool:execute_command>",
        "```tool:",
        "```bash",
        "```sh",
        "```zsh",
    ];

    // Spiritty's own reasoning wrapper takes precedence: it may contain literal `<think>`
    // quoted by the model, so the first `REASONING_CLOSE` (not the first legacy close tag)
    // is the authoritative boundary.
    if let Some(s) = text.find(crate::agent::tools::REASONING_OPEN) {
        let before = &text[..s];
        let after = &text[s + crate::agent::tools::REASONING_OPEN.len()..];
        if let Some(e) = after.find(crate::agent::tools::REASONING_CLOSE) {
            let thought = strip_residual_reasoning_tags(&after[..e]);
            let after_end = after[e + crate::agent::tools::REASONING_CLOSE.len()..].trim();
            let remaining = if before.trim().is_empty() {
                clean_response(after_end)
            } else {
                clean_response(&format!("{}\n\n{}", before.trim(), after_end))
            };
            return ParsedThought {
                thought: if thought.is_empty() {
                    None
                } else {
                    Some(thought)
                },
                is_completed: true,
                response: remaining,
            };
        }
        // Still streaming inside the reasoning block.
        let thought = strip_residual_reasoning_tags(after);
        return ParsedThought {
            thought: if thought.is_empty() {
                None
            } else {
                Some(thought)
            },
            is_completed: false,
            response: clean_response(before.trim()),
        };
    }

    // Find earliest open tag
    let earliest_open = crate::agent::tools::find_earliest_tag(text, OPEN_TAGS);

    if let Some((start, open_len)) = earliest_open {
        let before = &text[..start];
        let after_start = &text[start + open_len..];

        if let Some((end, close_len)) =
            crate::agent::tools::find_earliest_tag(after_start, CLOSE_TAGS)
        {
            let thought = strip_residual_reasoning_tags(&after_start[..end]);
            let after_end = after_start[end + close_len..].trim();
            let remaining = if before.trim().is_empty() {
                clean_response(after_end)
            } else {
                clean_response(&format!("{}\n\n{}", before.trim(), after_end))
            };
            let thought_opt = if thought.is_empty() {
                None
            } else {
                Some(thought)
            };
            return ParsedThought {
                thought: thought_opt,
                is_completed: true,
                response: remaining,
            };
        } else if let Some((tool_pos, _)) =
            crate::agent::tools::find_earliest_tag(after_start, TOOL_STARTS)
        {
            let thought = strip_residual_reasoning_tags(&after_start[..tool_pos]);
            let after_end = after_start[tool_pos..].trim();
            let remaining = if before.trim().is_empty() {
                clean_response(after_end)
            } else {
                clean_response(&format!("{}\n\n{}", before.trim(), after_end))
            };
            let thought_opt = if thought.is_empty() {
                None
            } else {
                Some(thought)
            };
            return ParsedThought {
                thought: thought_opt,
                is_completed: true,
                response: remaining,
            };
        } else if after_start.ends_with("</th")
            || after_start.ends_with("</thi")
            || after_start.ends_with("</thin")
        {
            let end = after_start.rfind("</th").unwrap_or(after_start.len());
            let thought = strip_residual_reasoning_tags(&after_start[..end]);
            let thought_opt = if thought.is_empty() {
                None
            } else {
                Some(thought)
            };
            return ParsedThought {
                thought: thought_opt,
                is_completed: true,
                response: clean_response(before.trim()),
            };
        } else {
            // Still streaming inside thought block
            let thought = strip_residual_reasoning_tags(after_start);
            let thought_opt = if thought.is_empty() {
                None
            } else {
                Some(thought)
            };
            return ParsedThought {
                thought: thought_opt,
                is_completed: false,
                response: clean_response(before.trim()),
            };
        }
    }

    ParsedThought {
        thought: None,
        is_completed: true,
        response: clean_response(text),
    }
}

/// True when a message carries reasoning with non-empty content (its "Think · "
/// toggle line is rendered and clickable).
fn has_visible_thought(content: &str) -> bool {
    const OPEN_TAGS: &[&str] = &[
        "<think>",
        "<thought>",
        "<thinking>",
        "<reasoning>",
        "<reflection>",
        "<plan>",
        "<thought_process>",
    ];
    if !content.contains(crate::agent::tools::REASONING_OPEN)
        && !OPEN_TAGS.iter().any(|tag| content.contains(tag))
    {
        return false;
    }
    extract_thought_block(content)
        .thought
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false)
}

/// Strips raw ChatML artifacts or raw tool call blocks if returned by local models
fn clean_response(text: &str) -> String {
    let mut cleaned = text.trim();
    if let Some(rest) = cleaned.strip_prefix("assistant\n") {
        cleaned = rest.trim();
    } else if let Some(rest) = cleaned.strip_prefix("assistant") {
        cleaned = rest.trim();
    }

    // Strip tool call blocks (```tool:...```) completely if they form actual fenced blocks
    let mut result = String::new();
    let mut remaining = cleaned;
    while let Some(start) = remaining.find("```tool:") {
        let line_start = remaining[..start].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let is_at_line_start = remaining[line_start..start]
            .chars()
            .all(|c| c == ' ' || c == '\t');
        let after = &remaining[start + 8..];
        let has_newline = after
            .find('\n')
            .map(|nl| after[..nl].trim().is_empty() || after[..nl].contains(':'))
            .unwrap_or(false);

        if is_at_line_start && has_newline {
            if let Some(end) = after.find("```") {
                result.push_str(&remaining[..line_start]);
                remaining = &after[end + 3..];
                continue;
            }
        }

        // Not an actual standalone tool block: keep the text and advance search past prefix
        result.push_str(&remaining[..start + 8]);
        remaining = after;
    }
    result.push_str(remaining);

    // Strip raw XML-like tool-call blocks some models emit inline in the visible
    // stream instead of via the tool protocol (<tool_calls>/<DSML>/<invoke>/<parameter>).
    strip_tool_call_xml(&result).trim().to_string()
}

/// Removes raw XML-like tool-call blocks leaked into the visible stream. Handles
/// both the standard form (`<tool_calls>…<invoke …>…</invoke></tool_calls>`) and the
/// hybrid/mangled delimiters some models emit — fullwidth-pipe tags without angle
/// brackets (`｜DSML｜｜tool_calls>` with U+FF5C pipes), and `<|DSML|>`-style opens.
/// A marker without any recognised closing tag (a stream cut mid-block) drops the
/// rest of the string; text before the block (and any rightmost trailing text) is kept.
fn strip_tool_call_xml(text: &str) -> String {
    // Opening markers: ASCII XML opens plus fullwidth-pipe / `<|…|>` variants.
    const OPENERS: &[&str] = &[
        "<tool_calls",
        "<DSML",
        "<invoke",
        "<parameter",
        "<skill",
        "<command",
        "\u{ff5c}DSML",
        "\u{ff5c}tool_calls",
        "\u{ff5c}invoke",
        "\u{ff5c}parameter",
        "\u{ff5c}skill",
        "\u{ff5c}command",
        "<|tool_calls",
        "<|DSML",
        "<|invoke",
        "<|parameter",
        "<|skill",
        "<|command",
    ];
    // Outermost closing tag preferred (cuts after it, preserving trailing text).
    const CLOSES: &[&str] = &[
        "</tool_calls>",
        "</DSML>",
        "</invoke>",
        "</parameter>",
        "</skill>",
        "</command>",
    ];

    // Normalize the hybrid GLM/Z.ai DSML scaffolding first: every variant maps to
    // clean tags. A marker WITH a preceding bracket dissolves (`<｜｜DSML｜｜invoke …>`
    // → `<invoke …>`); a bracket-LESS marker BECOMES the bracket (`｜DSML｜｜tool_calls>`
    // → `<|tool_calls>`, matched by the `<|…` openers below). Without this, the
    // `\u{ff5c}DSML` opener only matched at the second fullwidth pipe and left a
    // stray `<｜` residue on screen.
    let normalized;
    let text = if text.contains('\u{ff5c}') {
        normalized = text
            .replace('\u{ff5c}', "|")
            .replace("<||DSML||", "<")
            .replace("</||DSML||", "</")
            .replace("||DSML||", "<")
            .replace("<|DSML|", "<")
            .replace("</|DSML|", "</")
            .replace("|DSML|", "<")
            .replace("<||", "<")
            .replace("</||", "</")
            .replace("||>", ">")
            .replace("|>", ">");
        normalized.as_str()
    } else {
        text
    };

    let mut out = String::new();
    let mut remaining = text;
    loop {
        let mut best: Option<usize> = None;
        for o in OPENERS {
            if let Some(p) = remaining.find(o) {
                if best.is_none_or(|b| p < b) {
                    best = Some(p);
                }
            }
        }
        let Some(pos) = best else {
            out.push_str(remaining);
            break;
        };
        out.push_str(&remaining[..pos]);
        let tail = &remaining[pos..];
        // Cut after the OUTERMOST closing tag (e.g. </tool_calls>, not the inner
        // </invoke>); if none, drop to the end (a stream cut mid-block).
        let mut cut: Option<usize> = None;
        for c in CLOSES {
            if let Some(i) = tail.find(c) {
                let after = pos + i + c.len();
                cut = Some(cut.map_or(after, |c0| c0.max(after)));
            }
        }
        remaining = &remaining[cut.unwrap_or(remaining.len())..];
    }

    // Drop a dangling partial-tag fragment at the very end (stream cut mid-marker,
    // e.g. a lone `<|` or `</`): never legitimate prose at end-of-message.
    let trimmed = out.trim_end();
    let frag_len = if trimmed.ends_with("</") || trimmed.ends_with("<|") {
        Some(2)
    } else if trimmed.ends_with('<') {
        Some(1)
    } else {
        None
    };
    if let Some(n) = frag_len {
        out.truncate(trimmed.len() - n);
    }

    out.trim().to_string()
}

// =====================================================================
// Helpers (recovered after an accidental truncation): these are UNMODIFIED
// from the v0.4.5 baseline, restored verbatim; prompt_visual_rows is
// reconstructed to satisfy the contract used by app.rs and the prompt
// cursor/compose segmentation.
// =====================================================================

pub(crate) fn char_visual_width(c: char) -> usize {
    match c {
        '\t' => 4,
        '\n' | '\r' => 0,
        // Private use area glyphs (Nerd font powerline icons like  ,  )
        '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}' | '\u{100000}'..='\u{10fffd}' => 1,
        // Zero-width characters (variation selectors, zero-width joiner)
        '\u{fe00}'..='\u{fe0f}' | '\u{200b}'..='\u{200d}' => 0,
        _ => c.width().unwrap_or(1).max(1),
    }
}

pub(crate) fn str_visual_width(s: &str) -> usize {
    s.chars().map(char_visual_width).sum()
}

/// Renders a compact image preview using half-blocks (`▀`): each terminal cell carries
/// two pixels (top = foreground colour, bottom = background colour). The source RGBA is
/// nearest-neighbour downsampled (letterboxed, aspect preserved) to fit the area, so a
/// 64×16-pixel screenshot becomes ~32×8 cells without pulling an image widget or a new
/// dependency. Alpha is flattened over an assumed dark background.
fn render_halfblock_preview(rgba: &[u8], src_w: usize, src_h: usize, area: Rect, buf: &mut Buffer) {
    if area.width == 0 || area.height == 0 || src_w == 0 || src_h == 0 {
        return;
    }
    let expected = src_w.checked_mul(src_h).and_then(|n| n.checked_mul(4));
    if expected.map(|e| e != rgba.len()).unwrap_or(true) {
        return;
    }

    // Each cell = 2 pixel rows. Fit the image inside the area while keeping aspect (each
    // cell is ~2:1 in pixels). Leave the top-left region used; the rest stays blank.
    let cell_cols = area.width as usize;
    let cell_rows = area.height as usize;
    let pixel_rows_avail = cell_rows * 2;

    let scale = (cell_cols as f64 / src_w as f64)
        .min(pixel_rows_avail as f64 / src_h as f64)
        .min(1.0);
    let out_w = ((src_w as f64 * scale).round() as usize).max(1);
    let out_px_h = ((src_h as f64 * scale).round() as usize).max(1);
    let out_rows = out_px_h.div_ceil(2);

    // Centered offset to letterbox inside the area.
    let off_x = (area.width as usize).saturating_sub(out_w) / 2;
    let off_y = (area.height as usize).saturating_sub(out_rows) / 2;

    // Nearest-neighbour downsampling with a single pass over the output cells.
    for cy in 0..out_rows {
        for cx in 0..out_w {
            // Source pixel rows for top/bottom halves of this output cell.
            let src_y_top = ((cy * 2) as f64 * src_h as f64 / out_px_h as f64) as usize;
            let src_y_bot =
                (((cy * 2 + 1) as f64 * src_h as f64 / out_px_h as f64) as usize).min(src_h - 1);
            let src_x = (cx as f64 * src_w as f64 / out_w as f64) as usize;

            let top_c = pixel_at(rgba, src_w, src_x, src_y_top);
            let bot_c = pixel_at(rgba, src_w, src_x, src_y_bot);

            let bx = area.x + (off_x + cx) as u16;
            let by = area.y + (off_y + cy) as u16;
            if bx < area.right() && by < area.bottom() {
                let cell = &mut buf[(bx, by)];
                cell.set_char('▀').set_fg(top_c).set_bg(bot_c);
            }
        }
    }
}

/// Returns the RGBA pixel colour (as a ratatui `Color`) at `(x, y)`.
fn pixel_at(rgba: &[u8], width: usize, x: usize, y: usize) -> Color {
    let idx = (y * width + x) * 4;
    // RGB → a slightly indexable colour; flattened alpha over a dark backdrop.
    let (r, g, b) = match rgba.get(idx..idx + 4) {
        Some([r, g, b, a]) => flatten_over_dark(*r, *g, *b, *a),
        _ => (0, 0, 0),
    };
    Color::Rgb(r, g, b)
}

/// Flattens an RGBA pixel over an assumed near-black background (preview backdrop).
fn flatten_over_dark(r: u8, g: u8, b: u8, a: u8) -> (u8, u8, u8) {
    let a = a as u16;
    if a == 255 {
        return (r, g, b);
    }
    let back = 26u16;
    let out = |c: u8| {
        let c = c as u16;
        ((c * a + back * (255 - a)) / 255).min(255) as u8
    };
    (out(r), out(g), out(b))
}

/// Computes the exact number of visual rendered lines after wrapping at a given width,
/// accurately matching Ratatui's Paragraph word wrapping (Wrap { trim: false }).
fn compute_wrapped_lines_count(lines: &[Line], width: u16) -> u16 {
    if width == 0 {
        return lines.len() as u16;
    }
    let max_w = width as usize;
    let mut total: u16 = 0;

    for line in lines {
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        if text.is_empty() {
            total = total.saturating_add(1);
            continue;
        }

        for subline in text.split('\n') {
            if subline.is_empty() {
                total = total.saturating_add(1);
                continue;
            }

            let mut line_rows: u16 = 1;
            let mut current_col: usize = 0;

            for word in subline.split_inclusive(' ') {
                let trimmed = word.trim_end_matches(' ');
                let word_w = str_visual_width(trimmed);
                let trailing_spaces = word.len() - trimmed.len();

                if word_w == 0 {
                    if current_col + trailing_spaces <= max_w {
                        current_col += trailing_spaces;
                    } else {
                        line_rows = line_rows.saturating_add(1);
                        current_col = 0;
                    }
                    continue;
                }

                if current_col + word_w <= max_w {
                    if current_col + word_w + trailing_spaces <= max_w {
                        current_col += word_w + trailing_spaces;
                    } else {
                        line_rows = line_rows.saturating_add(1);
                        current_col = 0;
                    }
                } else {
                    if current_col > 0 {
                        line_rows = line_rows.saturating_add(1);
                    }

                    if word_w > max_w {
                        let mut rem = word_w;
                        while rem > max_w {
                            line_rows = line_rows.saturating_add(1);
                            rem -= max_w;
                        }
                        if rem + trailing_spaces <= max_w {
                            current_col = rem + trailing_spaces;
                        } else {
                            line_rows = line_rows.saturating_add(1);
                            current_col = 0;
                        }
                    } else if word_w + trailing_spaces <= max_w {
                        current_col = word_w + trailing_spaces;
                    } else {
                        line_rows = line_rows.saturating_add(1);
                        current_col = 0;
                    }
                }
            }

            total = total.saturating_add(line_rows);
        }
    }

    total
}

fn extract_tool_cmd_name(content: &str) -> &str {
    if let Some(start) = content.find('\'') {
        if let Some(end) = content[start + 1..].find('\'') {
            return &content[start + 1..start + 1 + end];
        }
    }
    ""
}

/// Pushes a single blank line only if the previous line is not already blank
fn push_blank_line(lines: &mut Vec<Line<'static>>) {
    if let Some(last) = lines.last() {
        let is_empty =
            last.spans.is_empty() || last.spans.iter().all(|s| s.content.trim().is_empty());
        if !is_empty {
            lines.push(Line::from(""));
        }
    }
}

/// A visual row of the prompt input: half-open byte range [byte_start, byte_end).
/// A row's end may include the terminating '\n' (see `prompt_move_cursor_vertical`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PromptRow {
    pub byte_start: usize,
    pub byte_end: usize,
}

/// Splits a prompt into visual rows matching the display/compose word-wrap at
/// `max_w` cells. Hard '\n' breaks start a new row; the last row of a subline
/// absorbs the terminating newline into its `byte_end` (so callers can strip it).
pub(crate) fn prompt_visual_rows(text: &str, max_w: usize) -> Vec<PromptRow> {
    let mut rows: Vec<PromptRow> = Vec::new();
    if max_w == 0 {
        if !text.is_empty() {
            rows.push(PromptRow {
                byte_start: 0,
                byte_end: text.len(),
            });
        }
        return rows;
    }

    let mut byte_offset = 0usize;
    let mut sub_iter = text.split('\n').peekable();
    while let Some(subline) = sub_iter.next() {
        let is_last = sub_iter.peek().is_none();
        let sub_start = byte_offset;
        let sub_end = sub_start + subline.len();
        byte_offset = sub_end + 1; // +1 for the separating '\n'

        if subline.is_empty() {
            rows.push(PromptRow {
                byte_start: sub_start,
                byte_end: sub_end,
            });
            continue;
        }

        let flush = |rows: &mut Vec<PromptRow>, a: usize, b: usize| {
            if b > a || a == sub_start {
                rows.push(PromptRow {
                    byte_start: a,
                    byte_end: b,
                });
            }
        };

        let mut row_start_rel = 0usize;
        let mut col = 0usize;
        let mut pos = 0usize;

        for word in subline.split_inclusive(' ') {
            let trimmed = word.trim_end_matches(' ');
            let word_w = str_visual_width(trimmed);
            let trailing = word.len() - trimmed.len();

            if col > 0 && col + word_w > max_w {
                flush(&mut rows, sub_start + row_start_rel, sub_start + pos);
                row_start_rel = pos;
                col = 0;
            }

            if word_w == 0 {
                col += trailing;
            } else if col + word_w + trailing <= max_w {
                col += word_w + trailing;
            } else if col + word_w <= max_w {
                // word fits, trailing spaces overflow to the next visual row
                flush(
                    &mut rows,
                    sub_start + row_start_rel,
                    sub_start + pos + word.len(),
                );
                row_start_rel = pos + word.len();
                col = 0;
            } else {
                // word too wide for one row: hard-split by cell width
                if col > 0 {
                    flush(&mut rows, sub_start + row_start_rel, sub_start + pos);
                    row_start_rel = pos;
                }
                let mut chunk_start = 0usize;
                let mut chunk_w = 0usize;
                for (i, ch) in trimmed.char_indices() {
                    let cw = char_visual_width(ch);
                    if chunk_w > 0 && chunk_w + cw > max_w {
                        flush(
                            &mut rows,
                            sub_start + row_start_rel + chunk_start,
                            sub_start + row_start_rel + i,
                        );
                        chunk_start = i;
                        chunk_w = 0;
                    }
                    chunk_w += cw;
                }
                col = chunk_w + trailing;
                row_start_rel = pos + word.len();
            }
            pos += word.len();
        }

        let row_end = if is_last { sub_end } else { byte_offset };
        rows.push(PromptRow {
            byte_start: sub_start + row_start_rel,
            byte_end: row_end,
        });
    }

    rows
}

/// Computes the cursor's visual `(row, column)` and the total number of input rows for
/// the multiline prompt. Delegates the wrapping to [`prompt_visual_rows`] so the cursor
/// display and the vertical cursor movement (`prompt_move_cursor_vertical`) always agree;
/// the two used to diverge (notably for words longer than the prompt width), which
/// stranded the cursor at the end of the wrong row and made the tail unreachable.
fn compute_prompt_cursor_and_lines(
    text: &str,
    cursor_byte_pos: usize,
    max_w: usize,
) -> (u16, u16, u16) {
    if max_w == 0 {
        return (0, 0, 1);
    }

    let rows = prompt_visual_rows(text, max_w);
    if rows.is_empty() {
        return (0, 0, 1);
    }

    let cursor = cursor_byte_pos.min(text.len());
    let row_idx = rows
        .iter()
        .rposition(|r| cursor >= r.byte_start)
        .unwrap_or(0);
    let row = &rows[row_idx];

    // A row's range includes its terminating '\n'; the cursor may rest on the content only.
    let content_end = if row.byte_end > row.byte_start && text.as_bytes()[row.byte_end - 1] == b'\n'
    {
        row.byte_end - 1
    } else {
        row.byte_end
    };
    let pos = cursor.min(content_end);
    let col = str_visual_width(&text[row.byte_start..pos]);

    (row_idx as u16, col as u16, rows.len() as u16)
}

#[cfg(test)]
mod recovered_regression_tests {
    use super::{
        clean_response, compute_prompt_cursor_and_lines, prompt_visual_rows,
        render_markdown_blocks, str_visual_width,
    };
    use ratatui::{text::Text, widgets::Paragraph, widgets::Wrap};

    fn spans_text(lines: &[ratatui::text::Line<'static>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Regression: the end cursor must land on the LAST visual row even when the prompt
    /// contains a word longer than the prompt width (hard-split wrapping). The old
    /// reimplementation kept the cursor on row 0 with a huge column, so the tail of the
    /// prompt was visually unreachable.
    #[test]
    fn cursor_at_end_lands_on_last_row_for_long_unbreakable_word() {
        let text = "a".repeat(140);
        for w in 20usize..=60 {
            let rows = prompt_visual_rows(&text, w);
            let (row, col, total) = compute_prompt_cursor_and_lines(&text, text.len(), w);
            assert_eq!(
                row as usize,
                rows.len() - 1,
                "w={w}: end cursor must be on the last row (got row {row} of {})",
                rows.len()
            );
            assert_eq!(total as usize, rows.len(), "w={w}: total rows mismatch");
            // 140 is a multiple of every width here except when it isn't; the column is the
            // width of the trailing chunk, always < max_w.
            assert!((col as usize) < w, "w={w}: column {col} must stay inside the row");
        }
    }

    /// Regression: cursor display must land the end cursor on the last visual row for a
    /// wrapped prompt (the display and the movement share `prompt_visual_rows`).
    #[test]
    fn cursor_end_lands_on_last_row_for_wrapped_text() {
        let text = "j'ai besoin de la gestion de la voix, un speech2txt qui se retrouve dans le prompt, j'ai trouvé ce plugin";
        for w in [40usize, 55, 71, 90] {
            let rows = prompt_visual_rows(text, w);
            let (row, _col, total) = compute_prompt_cursor_and_lines(text, text.len(), w);
            assert_eq!(row as usize, rows.len() - 1, "w={w}: end cursor row");
            assert_eq!(total as usize, rows.len(), "w={w}: total rows");
        }
    }

    /// The cursor lands at the start of the next row at a wrap boundary (not at the end of
    /// the previous row, where there is no cell left to draw it).
    #[test]
    fn cursor_at_wrap_boundary_is_start_of_next_row() {
        let text = "j'ai besoin de la gestion de la voix, un speech2txt qui se retrouve dans le prompt, j'ai trouvé ce plugin";
        let w = 71;
        let rows = prompt_visual_rows(text, w);
        let boundary = rows[1].byte_start;
        let (row, col, _total) = compute_prompt_cursor_and_lines(text, boundary, w);
        assert_eq!(row, 1);
        assert_eq!(col, 0);
    }

    /// A historical case (see `tests/basic_test.rs`) must keep its expected geometry.
    #[test]
    fn cursor_geometry_stable_for_historical_case() {
        let text = "Fais-moi un bilan complet de ma configuration graphique et Wayland : versions des pilotes Nvidia / Mesa, état de niri et écran, et utilisation VRAM actuelle sous forme de tableau.";
        let w = 74;
        let (_r, c_col, t_rows) = compute_prompt_cursor_and_lines(text, text.len(), w);
        let (_r2, c_col2, t_rows2) = compute_prompt_cursor_and_lines(text, text.len() - 1, w);
        assert_eq!(t_rows, 3);
        assert_eq!(t_rows2, 3);
        assert_eq!(c_col2, c_col - 1);
    }

    /// While a tool consent is pending for a command, the matching fence in the
    /// assistant text must be demoted to an inert snippet — the approval card is the
    /// single actionable surface (duplicate « Alt+N » vs « F10 » report). A fence that
    /// does NOT match the pending command keeps its interactive card.
    #[test]
    fn pending_approval_demotes_matching_command_card() {
        let text = "voici :\n```bash\necho hello\n```\n";
        let mut lines = Vec::new();
        let mut counter = 0usize;
        render_markdown_blocks(
            text,
            80,
            crate::i18n::Language::Fr,
            &mut lines,
            None,
            &mut counter,
            Some("echo hello"),
        );
        let joined = spans_text(&lines);
        assert!(!joined.contains("COMMANDE #"), "{joined}");
        assert!(!joined.contains("Alt + 1"), "{joined}");
        assert!(joined.contains("echo hello"), "{joined}");

        // A different pending command leaves the proposal card untouched.
        let mut lines2 = Vec::new();
        let mut counter2 = 0usize;
        render_markdown_blocks(
            text,
            80,
            crate::i18n::Language::Fr,
            &mut lines2,
            None,
            &mut counter2,
            Some("echo other"),
        );
        let joined2 = spans_text(&lines2);
        assert!(joined2.contains("COMMANDE #1"), "{joined2}");
        assert!(joined2.contains("Entrée"), "{joined2}");

        // With multiple proposals, Alt + 1 and Alt + 2 are rendered
        let multi_text = "cmd 1:\n```bash\necho one\n```\ncmd 2:\n```bash\necho two\n```\n";
        let mut lines3 = Vec::new();
        let mut counter3 = 0usize;
        render_markdown_blocks(
            multi_text,
            80,
            crate::i18n::Language::Fr,
            &mut lines3,
            None,
            &mut counter3,
            None,
        );
        let joined3 = spans_text(&lines3);
        assert!(joined3.contains("COMMANDE #1"), "{joined3}");
        assert!(joined3.contains("COMMANDE #2"), "{joined3}");
        assert!(joined3.contains("Alt + 1"), "{joined3}");
        assert!(joined3.contains("Alt + 2"), "{joined3}");
    }

    /// The reconstructed visual-row splitter must agree with ratatui's own wrapped
    /// line count for the same text/width (the authoritative oracle).
    #[test]
    fn prompt_visual_rows_matches_ratatui_line_count() {
        let cases = [
            ("hello world", 20),
            ("hello world this is a longer prompt that must wrap", 18),
            ("a b c d e f g", 8),
            ("line one\nline two\nline three", 15),
            ("  leading and trailing  spaces", 12),
            ("", 10),
        ];
        for (text, w) in cases {
            let n_rows = prompt_visual_rows(text, w).len();
            let par = Paragraph::new(Text::raw(text)).wrap(Wrap { trim: false });
            let expected = par.line_count(w as u16);
            assert_eq!(
                n_rows, expected,
                "row-count mismatch for {text:?} at width {w}"
            );
        }
    }

    #[test]
    fn prompt_visual_rows_ranges_are_contiguous_and_cover_text() {
        let text = "abc def ghi";
        let rows = prompt_visual_rows(text, 5);
        assert!(!rows.is_empty());
        assert_eq!(rows.first().unwrap().byte_start, 0);
        for pair in rows.windows(2) {
            assert_eq!(
                pair[0].byte_end, pair[1].byte_start,
                "gap/overlap between rows"
            );
        }
        assert_eq!(rows.last().unwrap().byte_end, text.len());
    }

    #[test]
    fn strip_balanced_tool_calls_block() {
        let msg = "Je relance.\n\n```bash\ncd /var/www/xorne/resa-prod\n```\n\n<tool_calls>\n<invoke name=\"exec_command\">\n<parameter name=\"command\" string=\"true\">cd /var/www && echo ok</parameter>\n</invoke>\n</tool_calls>";
        let cleaned = clean_response(msg);
        assert!(!cleaned.contains("<tool_calls>"));
        assert!(!cleaned.contains("exec_command"));
        assert!(cleaned.contains("Je relance."));
        assert!(cleaned.contains("```bash"));
    }

    #[test]
    fn sentinel_reasoning_wrapper_beats_literal_think_inside() {
        use super::extract_thought_block;
        use crate::agent::tools::{REASONING_CLOSE, REASONING_OPEN};
        // The model quotes `<think>`/`</think>` while reasoning about them; Spiritty's own
        // sentinel wrapper must be the boundary, and the visible answer must survive.
        let msg = format!(
            "{REASONING_OPEN}Je cite <think> et </think> littéraux.{REASONING_CLOSE}Réponse visible."
        );
        let parsed = extract_thought_block(&msg);
        assert_eq!(
            parsed.thought.as_deref(),
            Some("Je cite  et  littéraux."),
            "literal tags must be stripped from the reasoning, not treated as boundaries"
        );
        assert_eq!(parsed.response, "Réponse visible.");
        assert!(parsed.is_completed);
    }

    #[test]
    fn nested_think_keeps_reasoning_verbatim() {
        use super::extract_thought_block;
        // Real-world repro (session 20260830): GLM-style models emit their own <think>
        // inside the visible content in addition to the wrapper added for reasoning_content,
        // yielding <think><think>…</think>…. The extractor must not leak the inner literal tag.
        let msg = "<think><think>L'utilisateur voit toujours le fantôme. La cause : le cache dms.</think>Voici la solution :```bash\nrm -rf ~/.cache/DankMaterialShell\n```";
        let parsed = extract_thought_block(msg);
        assert_eq!(
            parsed.thought.as_deref(),
            Some("L'utilisateur voit toujours le fantôme. La cause : le cache dms.")
        );
        assert!(parsed.response.contains("Voici la solution :"));

        // A single normal block is untouched.
        let single = "<think>Réflexion normale.</think>Réponse.";
        let parsed2 = extract_thought_block(single);
        assert_eq!(parsed2.thought.as_deref(), Some("Réflexion normale."));
    }

    #[test]
    fn strip_fullwidth_pipe_hybrid_marker() {
        // Exact hybrid delimiter some models emit: fullwidth-pipe open, ASCII close.
        let msg = "Vérif en cours.\n\n\u{ff5c}DSML\u{ff5c}\u{ff5c}tool_calls>\n<invoke name=\"exec_command\">\n<parameter name=\"command\" string=\"true\">ls</parameter>\n</invoke>\n</tool_calls>";
        let cleaned = clean_response(msg);
        assert!(
            !cleaned.contains("DSML"),
            "fullwidth-pipe DSML marker must vanish"
        );
        assert!(!cleaned.contains("tool_calls"));
        assert_eq!(cleaned, "Vérif en cours.");
    }

    #[test]
    fn strip_unbalanced_drops_to_end() {
        let msg = "Réponse courte.\n\n<tool_calls>\n<invoke name=\"exec_command\">";
        assert_eq!(clean_response(msg), "Réponse courte.");
    }

    #[test]
    fn leaves_normal_markdown_untouched() {
        let msg = "Voici du code:\n\n```bash\necho hi\n```";
        assert_eq!(clean_response(msg), msg);
    }

    #[test]
    fn cursor_and_rows_are_self_consistent() {
        let text = "hello world wrapped prompt";
        let w = 12;
        let rows = prompt_visual_rows(text, w).len();
        let (_, _, total) = compute_prompt_cursor_and_lines(text, 0, w);
        assert_eq!(
            total,
            rows.max(1) as u16,
            "cursor total must match visual rows"
        );
    }

    #[test]
    fn strip_hybrid_dsml_block_leaves_no_residue() {
        // Exact live bytes: `<｜｜DSML｜｜…>` — the old opener `｜DSML` matched at the
        // SECOND fullwidth pipe and left a stray `<｜` (seen as `< |`) on screen.
        let msg = "Je relance :\n\n<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}tool_calls>\n<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}invoke name=\"exec_command\">\n<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}parameter name=\"command\" string=\"true\">uptime</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}parameter>\n</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}invoke>\n</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}tool_calls>";
        let cleaned = clean_response(msg);
        assert_eq!(cleaned, "Je relance :");
        assert!(!cleaned.contains('\u{ff5c}'), "fullwidth pipe residue");
        assert!(!cleaned.contains('<'), "angle-bracket residue");
    }

    #[test]
    fn strip_deepseek_nested_dsml_skill_leaves_no_residue() {
        let msg = "Voici l'analyse :\n\n<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}tool_calls>\n<invoke name=\"Bash\">\n<skill name=\"Bash\">\n<command>sed -n '625,660p' /tmp/file.qml</command>\n</skill>\n</invoke>\n</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}tool_calls>";
        let cleaned = clean_response(msg);
        assert_eq!(cleaned, "Voici l'analyse :");
        assert!(!cleaned.contains("DSML"));
        assert!(!cleaned.contains("Bash"));
        assert!(!cleaned.contains('<'));
    }

    #[test]
    fn strip_dangling_partial_marker_at_end() {
        // Stream cut right after the marker started: lone fragment at end-of-message.
        assert_eq!(
            clean_response("Texte et fin.\n\n<\u{ff5c}"),
            "Texte et fin."
        );
        assert_eq!(clean_response("Texte et fin.\n\n<|"), "Texte et fin.");
        assert_eq!(clean_response("Texte et fin.\n\n</"), "Texte et fin.");
        assert_eq!(clean_response("Texte et fin.\n\n<"), "Texte et fin.");
    }

    #[test]
    fn legit_lt_sign_mid_text_is_preserved() {
        assert_eq!(clean_response("compare a < b ici"), "compare a < b ici");
    }

    #[test]
    fn str_visual_width_counts_correctly() {
        assert_eq!(str_visual_width("abc"), 3);
        assert_eq!(str_visual_width("a b"), 3);
        assert_eq!(str_visual_width(""), 0);
    }

    #[test]
    fn render_code_snippet_box_displays_ctrl_shift_c_badge() {
        use super::render_code_snippet_box;
        use crate::i18n::Language;

        let mut lines = Vec::new();
        render_code_snippet_box(
            "print('hello world')",
            "python",
            80,
            Some(Language::Fr),
            &mut lines,
        );
        let full_text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            full_text.contains("Ctrl + Shift + C"),
            "Code snippet box should render the Ctrl + Shift + C shortcut badge"
        );
        assert!(
            full_text.contains("Copier le code"),
            "Code snippet box should render the copy action label in French"
        );

        let mut lines_en = Vec::new();
        render_code_snippet_box(
            "name: test",
            "yaml",
            80,
            Some(Language::En),
            &mut lines_en,
        );
        let full_text_en: String = lines_en
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            full_text_en.contains("Ctrl + Shift + C"),
            "Code snippet box should render the Ctrl + Shift + C shortcut badge"
        );
        assert!(
            full_text_en.contains("Copy code"),
            "Code snippet box should render the copy action label in English"
        );
    }

    #[test]
    fn render_markdown_table_expands_and_wraps_cells() {
        use super::render_table_block;

        let rows = [
            "| Service | Status | Description / Notes |",
            "|---|---|---|",
            "| nginx | ✅ Actif | Reverse proxy forwarding traffic to backend port 8080 smoothly without errors |",
            "| mariadb | ❌ Inactif | Database service failed to bind socket /run/mysqld/mysqld.sock after crash |",
        ];

        let mut lines = Vec::new();
        let panel_width = 70u16;
        render_table_block(&rows, panel_width, &mut lines);

        assert!(!lines.is_empty(), "Table should produce rendered lines");

        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();

        // Check border characters exist
        assert!(rendered.iter().any(|l| l.contains('│')));
        assert!(rendered.iter().any(|l| l.contains('├') && l.contains('┼') && l.contains('┤')));

        // Check text content is present
        assert!(rendered.iter().any(|l| l.contains("nginx")));
        assert!(rendered.iter().any(|l| l.contains("✅ Actif")));
        assert!(rendered.iter().any(|l| l.contains("mariadb")));
        assert!(rendered.iter().any(|l| l.contains("❌ Inactif")));

        // Check that long cell was wrapped across multiple lines
        assert!(rendered.iter().any(|l| l.contains("Reverse proxy forwarding")));
        assert!(rendered.iter().any(|l| l.contains("without errors") || l.contains("8080")));

        // Verify visual width of every table row is consistent and does not overflow panel
        for (idx, line) in rendered.iter().enumerate() {
            if line.contains('│') || line.contains('┌') || line.contains('├') || line.contains('└') {
                let vis_len = line.chars().count();
                assert!(
                    vis_len <= panel_width as usize + 2,
                    "Line {} exceeds budget: len={} text={}",
                    idx,
                    vis_len,
                    line
                );
            }
        }
    }
}

#[cfg(test)]
mod halfblock_preview_tests {
    use super::{flatten_over_dark, render_halfblock_preview};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    #[test]
    fn flatten_over_dark_ignores_opaque() {
        assert_eq!(flatten_over_dark(255, 0, 0, 255), (255, 0, 0));
        assert_eq!(flatten_over_dark(0, 255, 0, 255), (0, 255, 0));
    }

    #[test]
    fn flatten_over_dark_blends_transparency_towards_backdrop() {
        // 50% alpha red over a near-black backdrop (26,26,26): red dominates, g/b stay low.
        let (r, g, b) = flatten_over_dark(255, 0, 0, 128);
        assert!(r > 100 && r < 200, "r={}", r);
        assert!(g < 40, "g={}", g);
        assert!(b < 40, "b={}", b);
    }

    #[test]
    fn render_halfblock_marks_cells_with_upper_half_block() {
        // 2×2 opaque red image → 1×1 cell of `▀` with top=red, bottom=red.
        let rgba = vec![
            255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
        ];
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 4));
        render_halfblock_preview(&rgba, 2, 2, Rect::new(0, 0, 4, 4), &mut buf);

        // Centre region: the image occupies up to area dims; at least one `▀` cell exists.
        let mut found = false;
        for y in 0..4 {
            for x in 0..4 {
                if buf[(x, y)].symbol() == "▀" {
                    found = true;
                }
            }
        }
        assert!(found, "expected a half-block cell to be drawn");
    }
}

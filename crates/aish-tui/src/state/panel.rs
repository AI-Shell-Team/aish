use super::proactive::proactive_index;
use super::{
    CardState, DecisionCard, Detail, Focus, ProactiveDecision, ProactivePanel, Section, SideItem,
    Snapshot, TimelineItem,
};

/// The whole panel state: shell data plus UI-owned fields.
#[derive(Debug, Clone, Default)]
pub struct Panel {
    /// The latest snapshot, with [`Panel::notes`] already appended. This is
    /// what the layout paints.
    pub snapshot: Snapshot,
    /// The last snapshot exactly as the shell produced it, without the panel's
    /// own lines. Change detection compares against this one: `snapshot` always
    /// differs once a note exists, so comparing it would repaint and duplicate
    /// the notes on every tick.
    pub base: Snapshot,
    /// Which pane has the keyboard.
    pub focus: Focus,
    /// SIDE selection anchor: the selected row id.
    pub side_sel: Option<String>,
    /// The section `side_sel` lives in, so a vanished row can fall back to the
    /// same section before leaving it.
    pub side_anchor: Option<Section>,
    /// The selected pending card's id. Never points at a decided card.
    pub card_sel: Option<String>,
    /// The input draft.
    pub draft: String,
    /// Cursor position, in `char`s into [`Panel::draft`].
    pub cursor: usize,
    /// CHAT scroll: rows scrolled up from the bottom. Zero follows the end.
    ///
    /// [`Panel::sync_chat`] writes back the scroll the frame actually painted,
    /// so a manual scroll always starts from what is on screen — a pinned card
    /// offsets the window while this value still describes the last frame.
    pub chat_scroll: u16,
    /// The largest meaningful [`Panel::chat_scroll`] for the last frame, so
    /// holding `↑` stops at the first message instead of banking hundreds of
    /// rows the user then has to scroll back through one press at a time.
    pub chat_max: u16,
    /// The row at the top of the last painted window.
    ///
    /// The timeline is rebuilt wholesale every snapshot and the shell's notice
    /// ring is capped, so a browsing window would slide under the cursor
    /// whenever a line is appended — and once the ring is full, a line is also
    /// dropped from the front, which no row count can see. Anchoring on the row
    /// itself keeps the line being read exactly where it is in both cases;
    /// [`Panel::sync_chat`] re-finds it after each rebuild.
    pub chat_anchor: Option<crate::view::ChatAnchor>,
    /// The user scrolled CHAT by hand: stop pinning the selected card (§3).
    pub free_scroll: bool,
    /// The selected card must be brought into view: set by `[`/`]` and by
    /// entering CHAT, cleared by scrolling by hand or by `End`/`G`.
    ///
    /// Deliberately *not* set when a snapshot merely re-anchors the selection
    /// onto the oldest pending card (§2.2): a card arriving must not move the
    /// view, and neither must one that was already there.
    pub card_pin: bool,
    /// The selected card is off screen, so `y`/`n` must not decide it blind.
    ///
    /// Written back by [`Panel::sync_chat`] from the frame that was painted:
    /// the keys act on what the person can actually see, not on what the
    /// snapshot happens to select.
    pub card_hidden: bool,
    /// The visible SIDE rows, in display order, as last drawn. The layout
    /// refreshes it every frame; keys read it to move the selection.
    pub side_items: Vec<SideItem>,
    /// The slot `side_sel` occupied in the previous [`Panel::side_items`], so a
    /// vanished row can hand the cursor to the one that took its place instead
    /// of snapping to the section's first row.
    pub side_lost: Option<usize>,
    /// Whether a pending stop confirmation is armed, and for which session.
    pub confirm_stop: Option<String>,
    /// Whether a pending unschedule confirmation is armed, and for which timer.
    ///
    /// A separate field from [`Self::confirm_stop`] because the two confirm
    /// different things on different row kinds: one stops a worker, the other
    /// removes a timer. Sharing one field would let a stop confirmation be
    /// satisfied by a schedule row, which is the kind of cross-wiring that
    /// deletes the wrong job.
    pub confirm_unschedule: Option<String>,
    /// Whether a pending hard delete is armed, and for which session.
    ///
    /// Its own field for the same reason [`Self::confirm_unschedule`] has one,
    /// and for a stronger one: `x` cancels work that can be resumed, while `d`
    /// destroys the session for good, so the key that confirms the gentle
    /// action must never confirm the destructive one.
    pub confirm_delete: Option<String>,
    /// The session an answer is being composed for (`a` on a `◆ 等回答` row).
    ///
    /// `Some` turns the composer into the answer box: Enter sends
    /// [`AppHooks::answer_session`], `Esc` closes it and restores the ordinary
    /// composer. Its own field, for the same cross-wiring reasons the confirm
    /// fields have one — an answer must never land on a session the person did
    /// not select.
    pub answering: Option<String>,
    /// The conversation draft parked while an answer is being composed.
    ///
    /// Empty unless [`Self::answering`] is `Some`. See [`Self::open_answer`].
    pub answer_draft: String,
    /// The cursor into [`Self::answer_draft`], parked with it.
    pub answer_cursor: usize,
    /// The agent the hub's dialog composer is talking to.
    ///
    /// `Some` turns the composer into the dialog box: Enter sends
    /// [`AppHooks::converse_session`], `Esc` closes it. Its own field rather
    /// than a reuse of [`Self::answering`] because the two mean different
    /// things — an answer replies to a question the worker is parked on, a
    /// follow-up starts another turn in a session that already answered — and a
    /// host that supports one may not support the other.
    pub conversing: Option<String>,
    /// The conversation draft parked while a dialog message is being composed.
    ///
    /// Empty unless [`Self::conversing`] is `Some`. See [`Self::open_converse`].
    pub converse_draft: String,
    /// The cursor into [`Self::converse_draft`], parked with it.
    pub converse_cursor: usize,
    /// The help overlay.
    pub help: bool,
    /// The detail overlay, if open.
    pub detail: Option<Detail>,
    /// How many rows the detail overlay is scrolled down by.
    pub detail_scroll: u16,
    /// The proactive panel overlay, when open.
    pub proactive_panel: Option<ProactivePanel>,
    /// The panel's own feedback line: what the last key that never reached the
    /// supervisor had to say (`没有选中的待审批卡（用 [ ] 选）`).
    ///
    /// Deliberately *not* a CHAT timeline entry. A snapshot replaces the
    /// timeline wholesale, so a line that only lived there would flash for one
    /// frame; keeping it in a side ring and re-appending it on every snapshot
    /// was the previous design, and it meant a hint from a minute ago was
    /// redrawn below lines that arrived after it — the timeline reordered
    /// itself, and the same hint could appear twice. A single transient row
    /// below the timeline has neither failure: it is always the newest thing
    /// because nothing else can be newer, and it cannot duplicate because there
    /// is exactly one of it.
    pub hint: Option<String>,
    /// When [`Panel::hint`] was set, so it can expire on its own.
    pub hint_at: Option<std::time::Instant>,
    /// The Agent Hub overlay, when open.
    ///
    /// `None` is the console; `Some` takes the whole screen and the keyboard
    /// (the hub surface). The roster is a projection of
    /// [`Panel::snapshot`], so the same slow tick that refreshes the board also
    /// refreshes the hub — there is no second data source.
    pub hub: Option<crate::hub::Hub>,
}

impl Panel {
    /// Replace the snapshot, keeping UI-owned state, and re-anchor the CHAT
    /// selection.
    ///
    /// The SIDE anchor is not touched here: `side_items` is the row list the
    /// last frame drew, so re-anchoring against it would move the cursor onto a
    /// row the new snapshot no longer has. The caller re-derives the list
    /// (which re-anchors the side) right after this.
    pub fn apply_snapshot(&mut self, fresh: Snapshot) {
        self.base = fresh.clone();
        self.snapshot = fresh;
        self.reanchor_cards();
        // A selected proactive signal that fell out of the bounded log must not
        // keep acting like it is still on screen: fall back to the newest row.
        if let Some(proactive) = self.proactive_panel.as_mut() {
            if let Some(id) = proactive.selected.as_deref() {
                if proactive_index(self.snapshot.proactive.recent(), Some(id)).is_none() {
                    proactive.selected = None;
                }
            }
        }
        // The hub's roster is a projection of the snapshot, so an agent that
        // vanished (or a filter that stopped matching) must hand the cursor to
        // a row that is still there before the next key reads it.
        if let Some(hub) = self.hub.as_mut() {
            hub.reanchor(&self.snapshot);
        }
    }

    /// Whether the person has already asked for anything.
    ///
    /// The first submission starts work; every later one is conversation. What
    /// counts is a message actually sent — the shell's own timeline. A hint is
    /// not a conversation, and neither is a card.
    pub fn has_conversation(&self) -> bool {
        self.base
            .timeline
            .iter()
            .any(|item| matches!(item, TimelineItem::Message { .. }))
    }

    /// Re-anchor both selections against the current snapshot.
    pub fn reanchor(&mut self) {
        self.reanchor_cards();
        self.reanchor_side();
    }

    /// Adopt a decision locally, before the shell reports it.
    ///
    /// `y`/`n` call `hooks.decide` and then re-anchor, but the re-anchor reads
    /// `self.snapshot`, which still lists the card as pending until the next
    /// slow tick. The selection therefore stayed on the card just answered, and
    /// a second press inside that window answered it again — two `decide` calls
    /// for one decision, the second silently overriding the first.
    ///
    /// Marking the card `Submitted` drops it out of [`Snapshot::pending`], so
    /// [`Self::reanchor_cards`] moves the cursor to the next card that still
    /// needs an answer and [`Self::selected_card`] can never return it again.
    /// `base` is left alone: it is the shell's own copy and the change detection
    /// on the slow tick compares against it.
    pub fn mark_submitted(&mut self, id: &str) {
        for item in &mut self.snapshot.timeline {
            if let TimelineItem::Card(card) = item {
                if card.id == id && card.state.pending() {
                    card.state = CardState::Submitted;
                }
            }
        }
    }

    /// CHAT: a decided or vanished card falls to the oldest pending one, and no
    /// pending cards means no selection (§2.2).
    pub fn reanchor_cards(&mut self) {
        let still_pending = self
            .card_sel
            .as_ref()
            .is_some_and(|id| self.snapshot.card(id).is_some_and(|c| c.state.pending()));
        if !still_pending {
            // A replacement selection does not inherit the previous card's pin.
            self.card_pin = false;
            self.card_sel = self.snapshot.pending().next().map(|c| c.id.clone());
        }
    }

    /// Re-anchor the SIDE selection: an id that survived stays selected; a
    /// vanished one moves to its neighbour in the same section — the row that
    /// slid into its slot, or the one above it when it was last — and only
    /// leaves the section when the section emptied (§3).
    pub fn reanchor_side(&mut self) {
        if self
            .side_sel
            .as_ref()
            .is_some_and(|id| self.side_items.iter().any(|item| &item.id == id))
        {
            return;
        }
        let wanted = self.side_anchor.unwrap_or(Section::Auto);
        // `side_lost` is the slot the cursor used to sit in; the row now at
        // that index is the natural replacement, which is what keeps `↓` on a
        // freshly-pushed AUTO row instead of jumping to the section's oldest.
        let replacement = self
            .side_lost
            .and_then(|index| {
                let at = index.min(self.side_items.len().saturating_sub(1));
                self.side_items
                    .get(at)
                    .filter(|item| item.section == wanted)
            })
            .or_else(|| self.side_items.iter().find(|item| item.section == wanted))
            .or_else(|| {
                self.side_items
                    .iter()
                    .find(|item| item.section.index() > wanted.index())
            })
            .or_else(|| self.side_items.first());
        self.side_sel = replacement.map(|item| item.id.clone());
        if let Some(item) = replacement {
            self.side_anchor = Some(item.section);
        }
    }

    /// Select the oldest pending card and stop free-scrolling, so the card is
    /// in view. Called when CHAT takes focus (§3: entering CHAT lands on the
    /// oldest pending card unless one is already selected).
    pub fn focus_chat(&mut self) {
        self.focus = Focus::Chat;
        self.confirm_stop = None;
        self.confirm_delete = None;
        if self.selected_card().is_none() {
            self.card_sel = self.snapshot.pending().next().map(|c| c.id.clone());
        }
        self.follow_chat();
        // Entering CHAT is the person asking to see the card, so the selection
        // is brought into view. Nothing else pins it: a card arriving on its own
        // must not move the window (§2.2).
        self.card_pin = self.card_sel.is_some();
    }

    /// Cycle the card selection among pending cards, oldest to newest and
    /// wrapping. `delta` is `-1` for `[` and `+1` for `]`.
    ///
    /// Wrapping leaves free scroll so the card can be brought into view.
    pub fn step_card(&mut self, delta: isize) {
        let ids: Vec<String> = self.snapshot.pending().map(|c| c.id.clone()).collect();
        if ids.is_empty() {
            self.card_sel = None;
            return;
        }
        let current = self
            .card_sel
            .as_ref()
            .and_then(|sel| ids.iter().position(|id| id == sel));
        let next = match current {
            Some(index) => (index as isize + delta).rem_euclid(ids.len() as isize) as usize,
            None => {
                if delta > 0 {
                    0
                } else {
                    ids.len() - 1
                }
            }
        };
        self.card_sel = Some(ids[next].clone());
        // Bringing a card into view means leaving free scroll.
        self.follow_chat();
        self.card_pin = true;
    }

    /// The selected pending card, if any.
    pub fn selected_card(&self) -> Option<&DecisionCard> {
        let card = self.snapshot.card(self.card_sel.as_ref()?)?;
        card.state.pending().then_some(card)
    }

    /// Move the SIDE selection by `delta` rows across section boundaries.
    pub fn step_side(&mut self, delta: isize) {
        if self.side_items.is_empty() {
            self.side_sel = None;
            return;
        }
        let current = self
            .side_sel
            .as_ref()
            .and_then(|id| self.side_items.iter().position(|item| &item.id == id))
            .unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.side_items.len() as isize - 1) as usize;
        self.select_side(next);
    }

    /// Select the SIDE row at `index`, remembering its section as the anchor.
    fn select_side(&mut self, index: usize) {
        let Some(item) = self.side_items.get(index) else {
            return;
        };
        self.side_sel = Some(item.id.clone());
        self.side_anchor = Some(item.section);
    }

    /// Move the SIDE selection to the first row of the previous / next
    /// non-empty section. `delta` is `-1` for `PgUp`, `+1` for `PgDn`.
    pub fn step_side_section(&mut self, delta: isize) {
        if self.side_items.is_empty() {
            self.side_sel = None;
            return;
        }
        let current = self
            .side_sel
            .as_ref()
            .and_then(|id| self.side_items.iter().position(|item| &item.id == id))
            .unwrap_or(0);
        let section = self.side_items[current].section;
        let distinct: Vec<Section> = {
            let mut seen: Vec<Section> = Vec::new();
            for item in &self.side_items {
                if !seen.contains(&item.section) {
                    seen.push(item.section);
                }
            }
            seen
        };
        let at = distinct.iter().position(|s| *s == section).unwrap_or(0) as isize;
        let next = (at + delta).clamp(0, distinct.len() as isize - 1) as usize;
        let target = distinct[next];
        if let Some(index) = self
            .side_items
            .iter()
            .position(|item| item.section == target)
        {
            self.select_side(index);
        }
    }

    /// The selected SIDE item, if any.
    pub fn selected_side(&self) -> Option<&SideItem> {
        let id = self.side_sel.as_ref()?;
        self.side_items.iter().find(|item| &item.id == id)
    }

    /// Open the proactive panel overlay, replacing any other overlay.
    pub fn open_proactive(&mut self) {
        self.help = false;
        self.detail = None;
        self.detail_scroll = 0;
        self.proactive_panel = Some(ProactivePanel::default());
    }

    /// Index of the selected proactive decision in the bounded recent slice.
    ///
    /// `None` when the panel is closed or there are no decisions.
    pub fn selected_proactive_index(&self) -> Option<usize> {
        let panel = self.proactive_panel.as_ref()?;
        proactive_index(self.snapshot.proactive.recent(), panel.selected.as_deref())
    }

    /// The selected proactive decision, falling back to the newest one.
    pub fn selected_proactive(&self) -> Option<&ProactiveDecision> {
        let index = self.selected_proactive_index()?;
        self.snapshot.proactive.recent().get(index)
    }

    /// Move the proactive selection by `delta` decisions, clamped at the ends.
    pub fn step_proactive(&mut self, delta: isize) {
        let Some(panel) = self.proactive_panel.as_mut() else {
            return;
        };
        let recent = self.snapshot.proactive.recent();
        if recent.is_empty() {
            panel.selected = None;
            return;
        }
        let current =
            proactive_index(recent, panel.selected.as_deref()).unwrap_or(recent.len() - 1);
        let next = (current as isize + delta).clamp(0, recent.len() as isize - 1) as usize;
        panel.selected = if next + 1 == recent.len() {
            None
        } else {
            Some(recent[next].signal_id.clone())
        };
    }

    /// Scroll CHAT up (positive) or down, leaving free scroll either way.
    ///
    /// The delta is applied to the scroll the last frame painted, not to the
    /// anchor: a pinned card offsets the window while the anchor is still zero,
    /// so reading the anchor would make the first `↑` jump the view by the pin
    /// offset instead of moving one row.
    pub fn scroll_chat(&mut self, delta: i32) {
        let next = i32::from(self.chat_scroll) + delta;
        let max = i32::from(self.chat_max);
        self.chat_scroll = next.clamp(0, max) as u16;
        // Scrolling back to the newest row resumes following it: a person who
        // returned to the bottom wants the live end, not a frozen view.
        self.free_scroll = self.chat_scroll > 0;
        // A hand scroll is the person taking the window: the card no longer
        // pulls it, and `y`/`n` answer only what is actually on screen.
        self.card_pin = false;
        self.card_hidden = false;
        // The anchor describes the frame this scroll replaces. The next paint
        // records the row the new scroll lands on, so the drift correction is
        // never measured against a position the person already left.
        self.chat_anchor = None;
    }

    /// Snap CHAT back to the newest row and resume following it.
    pub fn follow_chat(&mut self) {
        self.chat_scroll = 0;
        self.free_scroll = false;
        self.card_pin = false;
        self.card_hidden = false;
        self.chat_anchor = None;
    }

    /// Adopt the scroll the frame actually painted, and remember whether the
    /// selected card made it into the window.
    ///
    /// The layout is the only thing that knows where the window ended up: a
    /// pinned card offsets it, a browsing window moves with the timeline's
    /// growth, and the clamp against `max_scroll` is the layout's. The keys act
    /// on this, not on the anchor they last wrote, so `↑` starts from the row on
    /// screen instead of jumping by the pin offset, and `y`/`n` answer only a
    /// card the person can see.
    ///
    /// The anchor is only recorded while browsing: a window that follows the end
    /// has no row to hold still, and pinning one would freeze it on the next
    /// append.
    pub(crate) fn sync_chat(&mut self, painted: &crate::view::ChatWindow) {
        self.chat_scroll = painted.scrolled;
        self.chat_max = painted.max_scroll;
        self.card_hidden = painted.card_hidden;
        self.chat_anchor = if self.free_scroll {
            painted.anchor.clone()
        } else {
            None
        };
    }

    /// Type one character at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        let at = self.byte_index(self.cursor);
        self.draft.insert(at, ch);
        self.cursor += 1;
    }

    /// Open the answer composer for `id`, parking the conversation draft.
    ///
    /// The composer used to type straight into [`Self::draft`], which made the
    /// answer and the conversation share one buffer. Two things followed: `Tab`
    /// walked the focus away mid-answer and the ordinary INPUT `Esc` then
    /// cleared the half-typed words, and coming back to SIDE and pressing Enter
    /// sent whatever had since been typed into INPUT as the answer.
    ///
    /// While the composer is open, [`Self::draft`] *is* the answer: every edit
    /// primitive and the input row keep working unchanged. The conversation's
    /// words wait in `answer_draft` and come back on [`Self::close_answer`].
    pub fn open_answer(&mut self, id: &str) {
        if self.answering.is_some() {
            return;
        }
        self.answering = Some(id.to_string());
        // Park the conversation's words; the composer starts empty.
        std::mem::swap(&mut self.draft, &mut self.answer_draft);
        std::mem::swap(&mut self.cursor, &mut self.answer_cursor);
    }

    /// Take the answer the composer holds, leaving the composer empty.
    ///
    /// `None` for a blank answer: an empty Enter must not reach the worker.
    pub fn take_answer(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            self.cursor = 0;
            return None;
        }
        self.cursor = 0;
        Some(std::mem::take(&mut self.draft))
    }

    /// Close the answer composer and restore the conversation draft.
    ///
    /// The answer words are dropped: the caller has already sent them, or
    /// abandoned them. What comes back is exactly what was parked, so a
    /// half-typed conversation line survives an answer round trip.
    pub fn close_answer(&mut self) {
        if self.answering.is_none() {
            return;
        }
        self.answering = None;
        self.draft.clear();
        self.cursor = 0;
        std::mem::swap(&mut self.draft, &mut self.answer_draft);
        std::mem::swap(&mut self.cursor, &mut self.answer_cursor);
    }

    /// Open the dialog composer for `id`, parking the conversation draft.
    ///
    /// The same swap [`Self::open_answer`] uses, so every editing primitive and
    /// the input row work unchanged while the composer is open. Its own pair of
    /// parked fields because an answer and a follow-up are different actions on
    /// different sessions, and one must never satisfy the other.
    pub fn open_converse(&mut self, id: &str) {
        if self.conversing.is_some() {
            return;
        }
        self.conversing = Some(id.to_string());
        std::mem::swap(&mut self.draft, &mut self.converse_draft);
        std::mem::swap(&mut self.cursor, &mut self.converse_cursor);
    }

    /// Take the dialog message the composer holds, leaving the composer empty.
    ///
    /// `None` for a blank message: an empty Enter must not reach the worker.
    pub fn take_converse(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            self.cursor = 0;
            return None;
        }
        self.cursor = 0;
        Some(std::mem::take(&mut self.draft))
    }

    /// Close the dialog composer and restore the conversation draft.
    pub fn close_converse(&mut self) {
        if self.conversing.is_none() {
            return;
        }
        self.conversing = None;
        self.draft.clear();
        self.cursor = 0;
        std::mem::swap(&mut self.draft, &mut self.converse_draft);
        std::mem::swap(&mut self.cursor, &mut self.converse_cursor);
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let at = self.byte_index(self.cursor - 1);
        self.draft.remove(at);
        self.cursor -= 1;
    }

    /// Delete the character under the cursor.
    pub fn delete_forward(&mut self) {
        if self.cursor >= self.char_len() {
            return;
        }
        let at = self.byte_index(self.cursor);
        self.draft.remove(at);
    }

    /// Move the cursor left / right, clamped.
    pub fn move_cursor(&mut self, delta: isize) {
        let len = self.char_len() as isize;
        self.cursor = (self.cursor as isize + delta).clamp(0, len) as usize;
    }

    /// Cursor to the start / end of the draft.
    pub fn jump_cursor(&mut self, end: bool) {
        self.cursor = if end { self.char_len() } else { 0 };
    }

    /// `Ctrl+U`: drop everything before the cursor.
    pub fn kill_to_start(&mut self) {
        let at = self.byte_index(self.cursor);
        self.draft.replace_range(..at, "");
        self.cursor = 0;
    }

    /// `Ctrl+W`: drop the word before the cursor.
    pub fn kill_word(&mut self) {
        let before: String = self.draft.chars().take(self.cursor).collect();
        let trimmed = before.trim_end();
        let keep = match trimmed.rfind(char::is_whitespace) {
            Some(index) => trimmed[..index].chars().count() + 1,
            None => 0,
        };
        let start = self.byte_index(keep);
        let end = self.byte_index(self.cursor);
        self.draft.replace_range(start..end, "");
        self.cursor = keep;
    }

    /// Feed one key into the composer as an edit, without the submit side
    /// effects `input_key` has: used by the answer composer, where Enter means
    /// "send the answer", not "send the conversation".
    pub fn insert_or_edit(&mut self, key: crate::app::Key) {
        match key {
            crate::app::Key::Char(ch) => self.insert_char(ch),
            crate::app::Key::Left => self.move_cursor(-1),
            crate::app::Key::Right => self.move_cursor(1),
            crate::app::Key::Home => self.jump_cursor(false),
            crate::app::Key::End => self.jump_cursor(true),
            crate::app::Key::Backspace => self.backspace(),
            crate::app::Key::Delete => self.delete_forward(),
            crate::app::Key::KillToStart => self.kill_to_start(),
            crate::app::Key::KillWord => self.kill_word(),
            _ => {}
        }
    }

    /// Take the draft, leaving it empty. `None` when the draft is blank: an
    /// empty Enter must not reach the supervisor.
    pub fn take_draft(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            self.cursor = 0;
            return None;
        }
        self.cursor = 0;
        Some(std::mem::take(&mut self.draft))
    }

    /// The draft split at the cursor: `(before, at, after)`.
    pub fn draft_at_cursor(&self) -> (String, Option<char>, String) {
        let chars: Vec<char> = self.draft.chars().collect();
        let before: String = chars.iter().take(self.cursor).collect();
        let at = chars.get(self.cursor).copied();
        let after: String = chars.iter().skip(self.cursor + 1).collect();
        (before, at, after)
    }

    /// Number of `char`s in the draft.
    pub fn char_len(&self) -> usize {
        self.draft.chars().count()
    }

    /// Byte index of the `char` index, saturating at the end.
    fn byte_index(&self, char_index: usize) -> usize {
        self.draft
            .char_indices()
            .nth(char_index)
            .map(|(at, _)| at)
            .unwrap_or(self.draft.len())
    }

    /// Whether an overlay owns the keyboard.
    pub fn overlay_open(&self) -> bool {
        self.help || self.detail.is_some() || self.proactive_panel.is_some() || self.hub.is_some()
    }

    /// Close every overlay.
    pub fn close_overlays(&mut self) {
        self.help = false;
        self.detail = None;
        self.detail_scroll = 0;
        self.proactive_panel = None;
        self.hub = None;
    }

    /// Show one feedback line under the timeline.
    ///
    /// One line at a time on purpose: the hint answers the key that was just
    /// pressed, and the next key supersedes it. An empty line clears it.
    pub fn say(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            self.hint = None;
            self.hint_at = None;
            return;
        }
        self.hint = Some(text);
        self.hint_at = Some(std::time::Instant::now());
    }

    /// Drop the hint once it has been on screen long enough to read.
    ///
    /// Returns whether anything was cleared, so the caller can repaint. A hint
    /// that outlives its key reads as a permanent message and crowds the
    /// timeline.
    pub fn expire_hint(&mut self, ttl: std::time::Duration) -> bool {
        if self.hint_at.is_none_or(|at| at.elapsed() < ttl) {
            return false;
        }
        self.hint = None;
        self.hint_at = None;
        true
    }

    /// Every selectable SIDE row, rebuilt by the layout each frame.
    pub fn set_side_items(&mut self, items: Vec<SideItem>) {
        // Where the cursor sits now, in the list about to be replaced. This is
        // the only moment both lists exist, so the neighbour lookup has to be
        // prepared here.
        self.side_lost = self
            .side_sel
            .as_ref()
            .and_then(|id| self.side_items.iter().position(|item| &item.id == id));
        self.side_items = items;
        self.reanchor_side();
        self.side_lost = None;
    }
}

#[derive(Debug, Clone)]
pub(crate) enum TextEdit {
    Insert(String),
    Paste(String),
    #[cfg(windows)]
    Clipboard {
        owner: usize,
        copy: bool,
    },
    Backspace,
    Delete,
    Move {
        right: bool,
        extend: bool,
    },
    LineBoundary {
        end: bool,
        extend: bool,
    },
    SelectAll,
    Enter,
}

impl TextEdit {
    pub fn is_shortcut(&self) -> bool {
        match self {
            Self::SelectAll => true,
            #[cfg(windows)]
            Self::Clipboard { .. } => true,
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TextUpdate {
    Changed,
    Submit,
}

pub(crate) struct TextBox {
    pub value: String,
    pub focused: bool,
    pub read_only: bool,
    pub multiline: bool,
    pub password: bool,
    pub overlay: bool,
    pub style: TextBoxStyle,
    anchor: usize,
    cursor: usize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Alignment {
    #[default]
    Start,
    Center,
    End,
}

impl Alignment {
    pub fn from_css(value: &str) -> Self {
        match value {
            "right" | "end" | "flex-end" => Self::End,
            "center" => Self::Center,
            _ => Self::Start,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct TextBoxStyle {
    pub rect: [f32; 4],
    pub clip: [f32; 4],
    pub color: [f32; 4],
    pub font_size: f32,
    pub font_weight: i32,
    pub italic: bool,
    pub horizontal: Alignment,
    pub vertical: Alignment,
}

impl Default for TextBoxStyle {
    fn default() -> Self {
        Self {
            rect: [0.0; 4],
            clip: [0.0; 4],
            color: [1.0; 4],
            font_size: 16.0,
            font_weight: 400,
            italic: false,
            horizontal: Alignment::Start,
            vertical: Alignment::Center,
        }
    }
}

#[cfg(windows)]
#[derive(PartialEq)]
pub(crate) struct TextBoxView {
    pub text: Vec<u16>,
    pub anchor: u32,
    pub cursor: u32,
    pub multiline: bool,
    pub style: TextBoxStyle,
}

impl TextBox {
    pub fn new(multiline: bool) -> Self {
        Self {
            value: String::new(),
            focused: false,
            read_only: false,
            multiline,
            password: false,
            overlay: false,
            style: TextBoxStyle::default(),
            anchor: 0,
            cursor: 0,
        }
    }

    pub fn set_text(&mut self, value: String) {
        if self.value != value {
            self.value = value;
            self.anchor = self.value.len();
            self.cursor = self.anchor;
        }
    }

    pub fn set_selection(&mut self, anchor: i32, cursor: i32) {
        let clamp = |position: i32| self.value.floor_char_boundary(position.max(0) as usize);
        self.anchor = clamp(anchor);
        self.cursor = clamp(cursor);
    }

    pub fn selection(&self) -> (i32, i32) {
        (self.anchor as i32, self.cursor as i32)
    }

    #[cfg(windows)]
    pub fn selected_text(&self) -> Option<&str> {
        if !self.focused || self.password || self.anchor == self.cursor {
            return None;
        }
        Some(&self.value[self.anchor.min(self.cursor)..self.anchor.max(self.cursor)])
    }

    #[cfg(windows)]
    pub fn view(&self) -> Option<TextBoxView> {
        if !self.focused || !self.overlay {
            return None;
        }
        let utf16_offset = |byte| {
            let prefix: &str = &self.value[..byte];
            if self.password {
                prefix.chars().count() as u32
            } else {
                prefix.encode_utf16().count() as u32
            }
        };
        let text = if self.password {
            vec![0x2022; self.value.chars().count()]
        } else {
            self.value.encode_utf16().collect()
        };
        Some(TextBoxView {
            text,
            anchor: utf16_offset(self.anchor),
            cursor: utf16_offset(self.cursor),
            multiline: self.multiline,
            style: self.style,
        })
    }

    pub fn apply(&mut self, edit: TextEdit) -> Option<TextUpdate> {
        if !self.focused {
            return None;
        }
        let start = self.anchor.min(self.cursor);
        let end = self.anchor.max(self.cursor);
        let previous_selection = (self.anchor, self.cursor);
        match edit {
            TextEdit::Enter if !self.multiline => return Some(TextUpdate::Submit),
            TextEdit::Enter => return self.replace(start, end, "\n"),
            TextEdit::Insert(text) => {
                let printable: String = text.chars().filter(|c| !c.is_control()).collect();
                if printable.is_empty() {
                    return None;
                }
                return self.replace(start, end, &printable);
            }
            TextEdit::Paste(text) => {
                let text: String = text
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .chars()
                    .filter(|&ch| !ch.is_control() || (self.multiline && matches!(ch, '\n' | '\t')))
                    .collect();
                if text.is_empty() {
                    return None;
                }
                return self.replace(start, end, &text);
            }
            #[cfg(windows)]
            TextEdit::Clipboard { .. } => return None,
            TextEdit::Backspace => {
                let start = if start == end {
                    self.previous_char(start)
                } else {
                    start
                };
                return self.replace(start, end, "");
            }
            TextEdit::Delete => {
                let end = if start == end {
                    self.next_char(end)
                } else {
                    end
                };
                return self.replace(start, end, "");
            }
            TextEdit::Move { right, extend } => {
                let position = match (right, !extend && start != end) {
                    (true, true) => end,
                    (false, true) => start,
                    (true, false) => self.next_char(self.cursor),
                    (false, false) => self.previous_char(self.cursor),
                };
                self.move_cursor(position, extend);
            }
            TextEdit::LineBoundary { end, extend } => {
                let position = if end {
                    self.value[self.cursor..]
                        .find('\n')
                        .map_or(self.value.len(), |offset| self.cursor + offset)
                } else {
                    self.value[..self.cursor]
                        .rfind('\n')
                        .map_or(0, |offset| offset + 1)
                };
                self.move_cursor(position, extend);
            }
            TextEdit::SelectAll => {
                self.anchor = 0;
                self.cursor = self.value.len();
            }
        }
        ((self.anchor, self.cursor) != previous_selection).then_some(TextUpdate::Changed)
    }

    fn previous_char(&self, position: usize) -> usize {
        self.value.floor_char_boundary(position.saturating_sub(1))
    }

    fn next_char(&self, position: usize) -> usize {
        self.value.ceil_char_boundary(position + 1)
    }

    fn move_cursor(&mut self, position: usize, extend: bool) {
        self.cursor = position;
        if !extend {
            self.anchor = position;
        }
    }

    fn replace(&mut self, start: usize, end: usize, replacement: &str) -> Option<TextUpdate> {
        if self.read_only || (start == end && replacement.is_empty()) {
            return None;
        }
        self.value.replace_range(start..end, replacement);
        self.move_cursor(start + replacement.len(), false);
        Some(TextUpdate::Changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_uses_utf8_byte_offsets() {
        let mut input = TextBox::new(false);
        input.focused = true;
        input.set_text("a🙂бc".into());
        input.set_selection(7, 1);
        assert_eq!(
            input.apply(TextEdit::Insert("ёж".into())),
            Some(TextUpdate::Changed)
        );
        assert_eq!(input.value, "aёжc");
        assert_eq!(input.selection(), (5, 5));

        assert_eq!(input.apply(TextEdit::Backspace), Some(TextUpdate::Changed));
        assert_eq!(input.value, "aёc");
        assert_eq!(input.selection(), (3, 3));
        assert_eq!(input.apply(TextEdit::Delete), Some(TextUpdate::Changed));
        assert_eq!(input.value, "aё");
        assert_eq!(input.apply(TextEdit::Delete), None);
    }

    #[test]
    fn enter_submits_a_single_line_and_edits_multiline_text() {
        let mut input = TextBox::new(false);
        assert_eq!(input.apply(TextEdit::Enter), None);
        input.focused = true;
        assert_eq!(input.apply(TextEdit::Enter), Some(TextUpdate::Submit));
        input.multiline = true;
        assert_eq!(input.apply(TextEdit::Enter), Some(TextUpdate::Changed));
        assert_eq!(input.value, "\n");
        input.read_only = true;
        assert_eq!(input.apply(TextEdit::Insert("text".into())), None);
    }

    #[test]
    fn select_all_and_paste_respect_the_text_box_mode() {
        let mut input = TextBox::new(false);
        input.focused = true;
        input.set_text("старый текст🙂".into());
        assert_eq!(input.apply(TextEdit::SelectAll), Some(TextUpdate::Changed));
        assert_eq!(
            input.apply(TextEdit::Paste("новый\r\nтекст".into())),
            Some(TextUpdate::Changed)
        );
        assert_eq!(input.value, "новыйтекст");

        input.multiline = true;
        input.apply(TextEdit::SelectAll);
        assert_eq!(
            input.apply(TextEdit::Paste("строка\r\nстрока".into())),
            Some(TextUpdate::Changed)
        );
        assert_eq!(input.value, "строка\nстрока");
    }

    #[cfg(windows)]
    #[test]
    fn overlay_shows_utf16_selection_and_masks_passwords() {
        let mut input = TextBox::new(false);
        input.focused = true;
        input.overlay = true;
        input.set_text("б🙂".into());
        input.apply(TextEdit::SelectAll);
        assert_eq!(input.selected_text(), Some("б🙂"));
        assert_eq!(input.view().unwrap().cursor, 3);
        input.password = true;
        assert_eq!(input.selected_text(), None);
        let view = input.view().unwrap();
        assert_eq!(view.text, [0x2022; 2]);
        assert_eq!(view.cursor, 2);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnsiState {
    Normal,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

#[derive(Default)]
pub(crate) struct LogAnsiSanitizer {
    state: Option<AnsiState>,
    csi_params: String,
}

impl LogAnsiSanitizer {
    pub(crate) fn new() -> Self {
        Self {
            state: Some(AnsiState::Normal),
            csi_params: String::new(),
        }
    }

    pub(crate) fn push(&mut self, chunk: &str) -> String {
        let mut output = String::with_capacity(chunk.len());
        let mut state = self.state.unwrap_or(AnsiState::Normal);

        for character in chunk.chars() {
            match state {
                AnsiState::Normal => {
                    if character == '\x1b' {
                        state = AnsiState::Escape;
                    } else {
                        output.push(character);
                    }
                }
                AnsiState::Escape => match character {
                    '[' => {
                        self.csi_params.clear();
                        state = AnsiState::Csi;
                    }
                    ']' => {
                        state = AnsiState::Osc;
                    }
                    _ => {
                        state = AnsiState::Normal;
                    }
                },
                AnsiState::Csi => {
                    if ('@'..='~').contains(&character) {
                        if should_emit_carriage_return(&self.csi_params, character) {
                            output.push('\r');
                        }
                        self.csi_params.clear();
                        state = AnsiState::Normal;
                    } else if self.csi_params.len() < 32 {
                        self.csi_params.push(character);
                    }
                }
                AnsiState::Osc => {
                    if character == '\x07' {
                        state = AnsiState::Normal;
                    } else if character == '\x1b' {
                        state = AnsiState::OscEscape;
                    }
                }
                AnsiState::OscEscape => {
                    if character == '\\' {
                        state = AnsiState::Normal;
                    } else if character != '\x1b' {
                        state = AnsiState::Osc;
                    }
                }
            }
        }

        self.state = Some(state);
        output
    }
}

fn should_emit_carriage_return(params: &str, final_char: char) -> bool {
    match final_char {
        'G' => params.is_empty() || params == "0" || params == "1",
        'K' => params == "2",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_ansi_line_rewrite_and_strips_sgr_across_chunks() {
        let mut sanitizer = LogAnsiSanitizer::new();
        let first = sanitizer.push("\x1b[32mDownloading\x1b[0m 20%\x1b[2");
        let second = sanitizer.push("K\x1b[1GDownloading 80%\x1b[K\n");
        assert_eq!(first, "Downloading 20%");
        assert_eq!(second, "\r\rDownloading 80%\n");
    }

    #[test]
    fn strips_osc_title_sequences() {
        let mut sanitizer = LogAnsiSanitizer::new();
        let cleaned = sanitizer.push("\x1b]0;build title\x07ready 100%\n");
        assert_eq!(cleaned, "ready 100%\n");
    }
}

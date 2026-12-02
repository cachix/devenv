//! Redact PTY text using the same Ghostty stream that renders the session.

use crate::escape::{MAX_STRING_PAYLOAD, SequenceEvent, route_complete_control};
use base64::{
    Engine as _, alphabet,
    engine::{DecodePaddingMode, general_purpose},
};
use devenv_mailbox::ShellOutputFilter;
use libghostty_vt::color::Rgb;
use libghostty_vt::terminal::{Boundary, StringEnd, StringIntroducer, Terminal};
use std::io;

const STRING_END: Boundary = Boundary::OSC_END
    .union(Boundary::DCS_END)
    .union(Boundary::APC_END);
const STRING_BOUNDARIES: Boundary = STRING_END
    .union(Boundary::OSC_START)
    .union(Boundary::DCS_START)
    .union(Boundary::APC_START);

const CLIPBOARD_BASE64: general_purpose::GeneralPurpose = general_purpose::GeneralPurpose::new(
    &alphabet::STANDARD,
    general_purpose::PAD.with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Clone, Copy)]
enum BufferedPayload {
    Colors(u16),
    Clipboard,
    Termcap,
}

/// Payload policy for a string Ghostty has entered. Ghostty owns the
/// transitions into and out of these strings, including aborts.
#[derive(Clone, Copy)]
enum Payload {
    OscCommand(u16),
    HyperlinkParams,
    DcsHeader { first_dollar: Option<bool> },
    Apc,
    Buffered { kind: BufferedPayload, start: usize },
    Text,
    Syntax,
}

pub(crate) struct TerminalOutputFilter {
    filter: Box<dyn ShellOutputFilter>,
    payload: Option<Payload>,
    // Render only complete UTF-8 while matching ground text. Otherwise a
    // write split in a character would make Ghostty report non-ground.
    text: Vec<u8>,
    control: Vec<u8>,
    // Ghostty stops on ESC, one byte before a complete seven-bit ST.
    awaiting_st: bool,
    // The legacy screen title (ESC k ... ST) has no string state in Ghostty.
    screen_title: bool,
}

impl TerminalOutputFilter {
    pub(crate) fn new(filter: Box<dyn ShellOutputFilter>) -> Self {
        Self {
            filter,
            payload: None,
            text: Vec::new(),
            control: Vec::new(),
            awaiting_st: false,
            screen_title: false,
        }
    }

    /// Apply filtered bytes to Ghostty and report each completed control before
    /// consuming more input. The caller can route or discard the reply generated
    /// at this boundary, even when the control has no host event.
    pub(crate) fn push(
        &mut self,
        terminal: &mut Terminal<'_, '_>,
        mut input: &[u8],
        mut on_control: impl FnMut(Option<SequenceEvent>) -> io::Result<()>,
    ) -> io::Result<()> {
        while let Some((&byte, _)) = input.split_first() {
            if std::mem::take(&mut self.awaiting_st) {
                if byte == b'\\' {
                    terminal.vt_write(&input[..1]);
                    append_control(&mut self.control, &input[..1]);
                    on_control(self.finish_control())?;
                    input = &input[1..];
                    continue;
                }
                // The ESC interrupted the string and starts a new control.
                self.start_control();
            }

            let (count, control_complete) = if byte == 0x1b {
                self.end_region(terminal);
                self.finish_buffered_payload(terminal);
                if self.screen_title {
                    self.screen_title = false;
                    self.awaiting_st = true;
                    append_control(&mut self.control, &input[..1]);
                    terminal.vt_write(&input[..1]);
                } else {
                    if self.payload.is_none() {
                        self.control.clear();
                    }
                    self.write_control(terminal, &input[..1], false)?;
                    if self.payload.is_none() && !self.awaiting_st {
                        self.start_control();
                    }
                }
                (1, false)
            } else if self.control == b"\x1b" && byte == b'k' {
                // Ghostty has consumed ESC. Complete it with a no-op in
                // place of the unsupported screen title opener.
                terminal.vt_write(b"\\");
                self.screen_title = true;
                append_control(&mut self.control, &input[..1]);
                (1, false)
            } else if let Some(payload) = self.payload {
                self.push_payload(terminal, payload, input)?
            } else if self.screen_title || terminal.is_vt_ground().map_err(io::Error::other)? {
                let count = prefix_len(input, |b| b == 0x1b);
                self.push_text(terminal, &input[..count]);
                (count, false)
            } else {
                let count = prefix_len(input, |b| b == 0x1b);
                self.write_control(terminal, &input[..count], true)?
            };
            if control_complete {
                on_control(self.finish_control())?;
            }
            input = &input[count..];
        }
        Ok(())
    }

    pub(crate) fn end_region(&mut self, terminal: &mut Terminal<'_, '_>) {
        self.filter.end_region(&mut self.text);
        self.emit_text(terminal, true);
    }

    fn push_text(&mut self, terminal: &mut Terminal<'_, '_>, input: &[u8]) {
        self.filter.push(input, &mut self.text);
        self.emit_text(terminal, false);
    }

    fn emit_text(&mut self, terminal: &mut Terminal<'_, '_>, end: bool) {
        let keep = if !end && self.payload.is_none() && !self.screen_title {
            self.text
                .utf8_chunks()
                .last()
                .map(|chunk| chunk.invalid())
                .filter(|tail| std::str::from_utf8(tail).is_err_and(|e| e.error_len().is_none()))
                .map_or(0, <[u8]>::len)
        } else {
            0
        };
        let emitted = self.text.len() - keep;
        if !self.screen_title && emitted != 0 {
            terminal.vt_write(&self.text[..emitted]);
        }
        if self.payload.is_some() || self.screen_title {
            append_control(&mut self.control, &self.text[..emitted]);
        }
        self.text.copy_within(emitted.., 0);
        self.text.truncate(keep);
    }

    /// Ghostty has consumed the string header. Supply the validated payload
    /// before the terminator, or cancel the string so an invalid field never
    /// reaches either terminal.
    fn finish_buffered_payload(&mut self, terminal: &mut Terminal<'_, '_>) -> bool {
        let Some(Payload::Buffered { kind, start }) = self.payload else {
            return true;
        };

        if self.prepare_payload(kind, start).is_some() {
            terminal.vt_write(&self.control[start..]);
            return true;
        }

        terminal.vt_write(b"\x18");
        self.payload = None;
        self.control.clear();
        false
    }

    fn prepare_payload(&mut self, kind: BufferedPayload, start: usize) -> Option<()> {
        let data = self.control.get(start..)?;
        if data.iter().any(|&b| b < 0x20 || b == 0x7f) {
            return None;
        }

        match kind {
            BufferedPayload::Colors(command) => valid_colors(command, data).then_some(()),
            BufferedPayload::Clipboard => {
                let separator = data.iter().position(|&b| b == b';')?;
                let (selection, encoded) = (&data[..separator], &data[separator + 1..]);
                if !selection
                    .iter()
                    .all(|b| matches!(b, b'c' | b'p' | b'q' | b's' | b'0'..=b'7'))
                {
                    return None;
                }
                if encoded == b"?" {
                    return Some(());
                }
                let mut decoded = CLIPBOARD_BASE64.decode(encoded).ok()?;
                self.filter.push(&decoded, &mut self.text);
                self.filter.end_region(&mut self.text);
                if self.text != decoded {
                    self.control.truncate(start + separator + 1);
                    self.control
                        .extend_from_slice(CLIPBOARD_BASE64.encode(&self.text).as_bytes());
                }
                decoded.fill(0);
                self.text.fill(0);
                self.text.clear();
                Some(())
            }
            BufferedPayload::Termcap => data
                .split(|&b| b == b';')
                .all(|name| {
                    !name.is_empty()
                        && name.len().is_multiple_of(2)
                        && name.iter().all(u8::is_ascii_hexdigit)
                })
                .then_some(()),
        }
    }

    fn start_control(&mut self) {
        self.control.clear();
        self.control.push(0x1b);
    }

    fn finish_control(&mut self) -> Option<SequenceEvent> {
        let event = route_complete_control(&mut self.control);
        self.control.clear();
        event
    }

    fn write_control(
        &mut self,
        terminal: &mut Terminal<'_, '_>,
        input: &[u8],
        until_ground: bool,
    ) -> io::Result<(usize, bool)> {
        let boundaries = if until_ground {
            STRING_BOUNDARIES | Boundary::GROUND
        } else {
            STRING_BOUNDARIES
        };
        let Some(stop) = terminal
            .vt_write_until(input, boundaries)
            .map_err(io::Error::other)?
        else {
            append_control(&mut self.control, input);
            return Ok((input.len(), false));
        };

        append_control(&mut self.control, &input[..stop.consumed]);
        let complete = match stop.end {
            Some(StringEnd::StEsc) => {
                self.awaiting_st = true;
                false
            }
            Some(StringEnd::Bel) => true,
            Some(_) => {
                self.control.clear();
                true
            }
            None => stop.reached.contains(Boundary::GROUND),
        };
        if stop.reached.intersects(STRING_END) {
            self.payload = None;
        }
        if stop.introducer == Some(StringIntroducer::C1)
            || stop.reached.contains(Boundary::APC_START)
        {
            // The host routing supports seven-bit OSC and DCS only.
            self.control.clear();
        }
        if stop.reached.contains(Boundary::OSC_START) {
            self.payload = Some(Payload::OscCommand(0));
        } else if stop.reached.contains(Boundary::DCS_START) {
            self.payload = Some(Payload::DcsHeader { first_dollar: None });
        } else if stop.reached.contains(Boundary::APC_START) {
            self.payload = Some(Payload::Apc);
        }
        Ok((stop.consumed, complete))
    }

    fn push_payload(
        &mut self,
        terminal: &mut Terminal<'_, '_>,
        payload: Payload,
        input: &[u8],
    ) -> io::Result<(usize, bool)> {
        let byte = input[0];
        let control = |b| {
            b < 0x20 || b == 0x7f || matches!(payload, Payload::Apc) && (0x80..=0x9f).contains(&b)
        };
        if control(byte) {
            self.end_region(terminal);
            if byte == 0x07
                && matches!(
                    payload,
                    Payload::Buffered {
                        kind: BufferedPayload::Colors(_) | BufferedPayload::Clipboard,
                        ..
                    }
                )
                && !self.finish_buffered_payload(terminal)
            {
                return Ok((1, true));
            }
            return self.write_control(terminal, &input[..1], false);
        }

        match payload {
            Payload::OscCommand(command) => match byte {
                b'0'..=b'9' => {
                    self.payload = Some(Payload::OscCommand(
                        command
                            .saturating_mul(10)
                            .saturating_add(u16::from(byte - b'0')),
                    ));
                }
                b';' => {
                    self.payload = Some(match command {
                        8 => Payload::HyperlinkParams,
                        4..=6 | 10..=19 | 104..=106 | 110..=119 => Payload::Buffered {
                            kind: BufferedPayload::Colors(command),
                            start: self.control.len() + 1,
                        },
                        52 => Payload::Buffered {
                            kind: BufferedPayload::Clipboard,
                            start: self.control.len() + 1,
                        },
                        _ => Payload::Text,
                    });
                }
                _ => {
                    self.payload = Some(Payload::Text);
                    return self.push_payload(terminal, Payload::Text, input);
                }
            },
            Payload::DcsHeader { first_dollar } => {
                self.payload = Some(match byte {
                    b'q' if self.control == b"\x1bP+" => Payload::Buffered {
                        kind: BufferedPayload::Termcap,
                        start: self.control.len() + 1,
                    },
                    b'q' if first_dollar == Some(true) => Payload::Syntax,
                    0x40..=0x7e => Payload::Text,
                    0x90 => Payload::DcsHeader { first_dollar: None },
                    0x20..=0x3f => Payload::DcsHeader {
                        first_dollar: Some(first_dollar.is_none() && byte == b'$'),
                    },
                    _ => payload,
                });
            }
            Payload::HyperlinkParams if byte == b';' => {
                self.end_region(terminal);
                self.payload = Some(Payload::Text);
            }
            Payload::Buffered { .. } => {
                let count = prefix_len(input, control);
                append_control(&mut self.control, &input[..count]);
                return Ok((count, false));
            }
            Payload::Syntax => {
                let count = prefix_len(input, control);
                return self.write_control(terminal, &input[..count], false);
            }
            _ => {
                let count = prefix_len(input, |b| {
                    control(b) || matches!(payload, Payload::HyperlinkParams) && b == b';'
                });
                self.push_text(terminal, &input[..count]);
                return Ok((count, false));
            }
        }

        self.write_control(terminal, &input[..1], false)
    }
}

fn valid_colors(command: u16, data: &[u8]) -> bool {
    let mut fields = data.split(|&b| b == b';').filter(|field| !field.is_empty());
    let color = |field: &[u8]| field == b"?" || Rgb::parse(field).is_ok();
    let number = |field: &[u8]| {
        if !field.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(field).ok()?.parse::<u16>().ok()
    };
    let valid_index = |field: &[u8]| {
        let max = if matches!(command, 4 | 104) { 260 } else { 4 };
        number(field).is_some_and(|index| index <= max)
    };

    match command {
        4 | 5 => {
            while let Some(index) = fields.next() {
                if !valid_index(index) || !fields.next().is_some_and(color) {
                    return false;
                }
            }
            true
        }
        6 | 106 => {
            data.is_empty()
                || matches!((fields.next(), fields.next(), fields.next()), (Some(index), Some(mode), None) if valid_index(index) && number(mode).is_some())
        }
        10..=19 => fields.all(color),
        104 | 105 => fields.all(valid_index),
        110..=119 => fields.next().is_none(),
        _ => false,
    }
}

fn append_control(control: &mut Vec<u8>, bytes: &[u8]) {
    if control.is_empty() {
        return;
    }
    // Keep the existing DCS and title buffering limit. OSC can carry
    // larger payloads, for instance clipboard data.
    if control.starts_with(b"\x1b]") || control.len() + bytes.len() <= MAX_STRING_PAYLOAD + 2 {
        control.extend_from_slice(bytes);
    } else {
        control.clear();
    }
}

fn prefix_len(input: &[u8], stop: impl FnMut(u8) -> bool) -> usize {
    input.iter().copied().position(stop).unwrap_or(input.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt_utils::{active_point, row_plain_text};

    #[derive(Debug, Default)]
    struct RedactToken(Vec<u8>);

    impl ShellOutputFilter for RedactToken {
        fn push(&mut self, input: &[u8], _: &mut Vec<u8>) {
            self.0.extend_from_slice(input);
        }

        fn end_region(&mut self, output: &mut Vec<u8>) {
            // This fixture's matcher buffers entire regions so a change in
            // read boundaries cannot hide an incorrectly split text region.
            let mut text = self.0.as_slice();
            while let Some(offset) = text.windows(5).position(|part| part == b"token") {
                output.extend_from_slice(&text[..offset]);
                output.extend_from_slice(b"[MASKED]");
                text = &text[offset + 5..];
            }
            output.extend_from_slice(text);
            self.0.clear();
        }
    }

    fn collect(
        filter: &mut TerminalOutputFilter,
        terminal: &mut Terminal<'_, '_>,
        bytes: &[u8],
        events: &mut Vec<SequenceEvent>,
    ) {
        filter
            .push(terminal, bytes, |event| {
                events.extend(event);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn ghostty_frames_sanitized_host_controls_and_renders_filtered_text() {
        let input = b"token\x1b[?2004h\x1b]0;token\x07\x1b]8;id=token;https://example.test/token\x1b\\\x1b]10;?\x1b\\\x1bP$qm\x1b\\\x1bP1qtoken\x1b\\\x1b_token\x1b\\\x1bkterminal token\x1b\\token";
        for split in 0..=input.len() {
            let mut vt = Terminal::new(80, 24).unwrap();
            let mut filter = TerminalOutputFilter::new(Box::<RedactToken>::default());
            let mut events = Vec::new();
            collect(&mut filter, &mut vt, &input[..split], &mut events);
            collect(&mut filter, &mut vt, &input[split..], &mut events);
            filter.end_region(&mut vt);
            // The old scanner supplies the expected event shapes for these
            // complete, well-formed controls.
            let expected = crate::escape::EscapeScanner::new().scan(
                b"\x1b[?2004h\x1b]0;[MASKED]\x07\x1b]8;id=[MASKED];https://example.test/[MASKED]\x1b\\\x1b]10;?\x1b\\\x1bP$qm\x1b\\\x1bP1q[MASKED]\x1b\\\x1bkterminal [MASKED]\x1b\\",
            );
            assert_eq!(events, expected, "split at {split}");
            assert_eq!(vt.title().unwrap(), b"[MASKED]");
            assert_eq!(
                row_plain_text(&vt, active_point(0)).trim(),
                "[MASKED][MASKED]"
            );
        }
    }

    #[test]
    fn malformed_and_cancelled_dcs_do_not_reach_the_host() {
        for input in [
            b"\x1bP$qtoken\x1b\\token".as_slice(),
            b"\x1bP$\x00qtoken\x1b\\token",
            b"\x1bP$qm\x18token\x1b\\",
            b"\x1bP$qm\x1atoken\x1b\\",
            b"\x1bP$qtoken\x1b[0mtoken",
        ] {
            for split in 0..=input.len() {
                let mut vt = Terminal::new(80, 24).unwrap();
                let mut filter = TerminalOutputFilter::new(Box::<RedactToken>::default());
                let mut events = Vec::new();
                collect(&mut filter, &mut vt, &input[..split], &mut events);
                collect(&mut filter, &mut vt, &input[split..], &mut events);
                filter.end_region(&mut vt);
                assert!(events.is_empty(), "input {input:?}, split at {split}");
                assert_eq!(row_plain_text(&vt, active_point(0)).trim(), "[MASKED]");
            }
        }
    }

    #[test]
    fn interrupted_controls_resume_host_routing_at_the_next_sequence() {
        let input = b"\x1bP$qm\x1b[?2004h\x1b[?2004\x18\x1b]0;token\x1b\\\x1b[18t\x1b[5n\x1b=";
        let expected = crate::escape::EscapeScanner::new()
            .scan(b"\x1b[?2004h\x1b]0;[MASKED]\x1b\\\x1b[18t\x1b[5n\x1b=");
        for split in 0..=input.len() {
            let mut vt = Terminal::new(80, 24).unwrap();
            let mut filter = TerminalOutputFilter::new(Box::<RedactToken>::default());
            let mut events = Vec::new();
            collect(&mut filter, &mut vt, &input[..split], &mut events);
            collect(&mut filter, &mut vt, &input[split..], &mut events);
            filter.end_region(&mut vt);
            assert_eq!(events, expected, "split at {split}");
            assert_eq!(vt.title().unwrap(), b"[MASKED]");
        }
    }

    #[test]
    fn buffered_payloads_preserve_controls_and_filter_decoded_clipboard_text() {
        let input = concat!(
            "\x1b]4;1;red;2;?\x07",
            "\x1b]10;rgb:12/34/56\x1b\\",
            "\x1b]52;c;dG9rZW4=\x1b\\",
            "\x1b]52;c;?\x07",
            "\x1bP+q544e;436f\x1b\\",
        )
        .as_bytes();
        let expected = crate::escape::EscapeScanner::new().scan(
            concat!(
                "\x1b]4;1;red;2;?\x07",
                "\x1b]10;rgb:12/34/56\x1b\\",
                "\x1b]52;c;W01BU0tFRF0=\x1b\\",
                "\x1b]52;c;?\x07",
                "\x1bP+q544e;436f\x1b\\",
            )
            .as_bytes(),
        );

        for split in 0..=input.len() {
            let mut vt = Terminal::new(80, 24).unwrap();
            let mut filter = TerminalOutputFilter::new(Box::<RedactToken>::default());
            let mut events = Vec::new();
            collect(&mut filter, &mut vt, &input[..split], &mut events);
            collect(&mut filter, &mut vt, &input[split..], &mut events);
            assert_eq!(events, expected, "split at {split}");
            assert_eq!(
                vt.fg_color().unwrap(),
                Some(Rgb {
                    r: 0x12,
                    g: 0x34,
                    b: 0x56
                })
            );
        }
    }

    #[test]
    fn malformed_buffered_payloads_are_cancelled_before_applying() {
        for input in [
            b"\x1b]10;#123456;token\x07token".as_slice(),
            b"\x1b]4;1;token\x1b\\token",
            b"\x1b]4;1;red\x00\x07token",
            b"\x1b]52;c;!token\x07token",
            b"\x1bP+q544e;token\x1b\\token",
            b"\x1b]10;#123456\x18token",
        ] {
            for split in 0..=input.len() {
                let mut vt = Terminal::new(80, 24).unwrap();
                let color = vt.fg_color().unwrap();
                let mut filter = TerminalOutputFilter::new(Box::<RedactToken>::default());
                let mut events = Vec::new();
                collect(&mut filter, &mut vt, &input[..split], &mut events);
                collect(&mut filter, &mut vt, &input[split..], &mut events);
                filter.end_region(&mut vt);
                assert!(events.is_empty(), "input {input:?}, split at {split}");
                assert_eq!(vt.fg_color().unwrap(), color);
                assert_eq!(row_plain_text(&vt, active_point(0)).trim(), "[MASKED]");
            }
        }
    }

    #[test]
    fn a_split_utf8_character_does_not_put_the_terminal_in_control_state() {
        #[derive(Debug)]
        struct Copy;
        impl ShellOutputFilter for Copy {
            fn push(&mut self, input: &[u8], output: &mut Vec<u8>) {
                output.extend_from_slice(input);
            }
            fn end_region(&mut self, _: &mut Vec<u8>) {}
        }

        let mut vt = Terminal::new(80, 24).unwrap();
        let mut filter = TerminalOutputFilter::new(Box::new(Copy));
        let mut output = Vec::new();
        collect(&mut filter, &mut vt, b"\xf0\x9f", &mut output);
        assert!(vt.is_vt_ground().unwrap());
        assert!(output.is_empty());
        collect(&mut filter, &mut vt, b"\x8c\xb1", &mut output);
        assert!(output.is_empty());
        assert_eq!(row_plain_text(&vt, active_point(0)).trim(), "🌱");
    }
}

//! Byte-preserving iniProperties/1 scalar operations. Ranges refer to the
//! original bytes so replacing one property never serializes the rest of the INI.
use std::ops::Range;

#[derive(Debug, Clone, Copy)]
pub enum IdentifierCase {
    Exact,
    AsciiInsensitive,
}
impl IdentifierCase {
    fn matches(self, left: &str, right: &str) -> bool {
        match self {
            Self::Exact => left == right,
            Self::AsciiInsensitive => left.eq_ignore_ascii_case(right),
        }
    }
}
#[derive(Debug)]
pub struct Scalar<'a> {
    pub section: &'a str,
    pub key: &'a str,
    pub case: IdentifierCase,
    pub allowed_values: &'a [String],
}
struct Location {
    line: Range<usize>,
    value: Range<usize>,
}

impl Scalar<'_> {
    fn validate_value(&self, value: &str) -> Result<(), &'static str> {
        if value.len() > 4096
            || value.trim() != value
            || value.ends_with('\\')
            || value.contains([';', '#'])
            || value.chars().any(char::is_control)
            || (!self.allowed_values.is_empty() && !self.allowed_values.iter().any(|v| v == value))
        {
            return Err("Unsupported INI scalar value");
        }
        Ok(())
    }

    fn locate(&self, bytes: &[u8]) -> Result<(Option<Location>, Option<usize>), &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "INI must be UTF-8")?;
        let content = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut offset = text.len() - content.len();
        let mut selected = false;
        let mut section_end = None;
        let mut found = None;
        for line in content.split_inclusive('\n') {
            let body = line
                .strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(line);
            if body.contains(['\0', '\r']) {
                return Err("Unsupported INI encoding or newline");
            }
            let trimmed = body.trim();
            if trimmed.starts_with('[') {
                let name = trimmed
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .filter(|s| !s.is_empty() && !s.contains(['[', ']']))
                    .ok_or("Ambiguous INI section")?;
                selected = self.case.matches(name, self.section);
                if selected && section_end.is_some() {
                    return Err("Repeated selected INI section");
                }
                if selected {
                    section_end = Some(offset + line.len());
                }
            } else if selected && !trimmed.is_empty() && !trimmed.starts_with([';', '#']) {
                let (name, value) = body
                    .split_once('=')
                    .ok_or("Unsupported INI property or continuation")?;
                if body.ends_with('\\') {
                    return Err("Unsupported INI continuation");
                }
                if name
                    .trim()
                    .strip_prefix(['+', '-', '.', '!', '@'])
                    .is_some_and(|name| self.case.matches(name, self.key))
                {
                    return Err("Ordered INI properties are unsupported");
                }
                if self.case.matches(name.trim(), self.key) {
                    if found.is_some() {
                        return Err("Repeated selected INI property");
                    }
                    self.validate_value(value)?;
                    found = Some(Location {
                        line: offset..offset + line.len(),
                        value: offset + name.len() + 1..offset + body.len(),
                    });
                }
            }
            offset += line.len();
        }
        Ok((found, section_end))
    }

    pub fn read<'a>(&self, bytes: &'a [u8]) -> Result<Option<&'a [u8]>, &'static str> {
        Ok(self.locate(bytes)?.0.map(|loc| &bytes[loc.value]))
    }

    /// Insert only an explicitly supplied cloud scalar into an initialized INI.
    /// Missing local files still require initialization by the application.
    pub fn patch(&self, bytes: &[u8], replacement: Option<&[u8]>) -> Result<Vec<u8>, &'static str> {
        let (location, section_end) = self.locate(bytes)?;
        let Some(loc) = location else {
            let Some(value) = replacement else {
                return Ok(bytes.to_vec());
            };
            let value = std::str::from_utf8(value).map_err(|_| "INI scalar must be UTF-8")?;
            self.validate_value(value)?;
            let simple = |ch: u8| ch.is_ascii_alphanumeric() || b"._-".contains(&ch);
            if self.section.is_empty()
                || !self.section.bytes().all(simple)
                || self.key.is_empty()
                || self.key.starts_with(['[', '.', '-'])
                || !self.key.bytes().all(|c| simple(c) || b"[]".contains(&c))
            {
                return Err("Unsafe INI identifier for insertion");
            }
            let at = section_end.unwrap_or(bytes.len());
            let prefix = &bytes[..at];
            let bom = b"\xef\xbb\xbf";
            let before = prefix.strip_prefix(bom).unwrap_or(prefix);
            if before.trim_ascii_end().ends_with(b"\\") {
                return Err("Unsupported INI continuation at insertion point");
            }
            let newline = if prefix
                .iter()
                .rposition(|b| *b == b'\n')
                .or_else(|| bytes.iter().position(|b| *b == b'\n'))
                .is_some_and(|n| n > 0 && bytes[n - 1] == b'\r')
            {
                "\r\n"
            } else {
                "\n"
            };
            let mut insert = String::new();
            if !before.is_empty() && !before.ends_with(b"\n") {
                insert.push_str(newline);
            }
            if section_end.is_none() {
                insert.push_str(&format!("[{}]{newline}", self.section));
            }
            insert.push_str(&format!("{}={value}", self.key));
            if at < bytes.len() || bytes.ends_with(b"\n") {
                insert.push_str(newline);
            }
            let mut output = bytes.to_vec();
            output.splice(at..at, insert.bytes());
            return Ok(output);
        };
        let mut output = bytes.to_vec();
        match replacement {
            None => {
                output.drain(loc.line);
            }
            Some(value) => {
                self.validate_value(
                    std::str::from_utf8(value).map_err(|_| "INI scalar must be UTF-8")?,
                )?;
                output.splice(loc.value, value.iter().copied());
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn slot() -> Scalar<'static> {
        Scalar {
            section: "Slots",
            key: "Slot[0]",
            case: IdentifierCase::AsciiInsensitive,
            allowed_values: &[],
        }
    }

    #[test]
    fn patch_preserves_every_unselected_byte_and_distinguishes_deletion() {
        let ini = b"\xef\xbb\xbf; keep\r\n[sLoTs]\r\nsLOT[0]=\r\nOther=local\n# tail";
        assert_eq!(slot().read(ini).unwrap(), Some(&b""[..]));
        let changed = slot().patch(ini, Some(b"progress")).unwrap();
        assert_eq!(
            changed,
            b"\xef\xbb\xbf; keep\r\n[sLoTs]\r\nsLOT[0]=progress\r\nOther=local\n# tail"
        );
        let deleted = slot().patch(&changed, None).unwrap();
        assert_eq!(
            deleted,
            b"\xef\xbb\xbf; keep\r\n[sLoTs]\r\nOther=local\n# tail"
        );
        assert_eq!(slot().read(&deleted).unwrap(), None);
        assert_eq!(
            slot()
                .read(&slot().patch(&deleted, Some(b"")).unwrap())
                .unwrap(),
            Some(b"".as_slice())
        );
    }

    #[test]
    fn missing_section_uses_received_value_and_preserves_other_bytes() {
        let ini = b"\xef\xbb\xbf[Graphics]\r\nValue=1\r\n; keep";
        let changed = slot().patch(ini, Some(b"progress")).unwrap();
        assert_eq!(
            changed,
            [ini.as_slice(), b"\r\n[Slots]\r\nSlot[0]=progress"].concat()
        );
        assert_eq!(slot().read(&changed).unwrap(), Some(b"progress".as_slice()));
        assert!(
            slot()
                .patch(b"[Slots]\n+Slot[0]=old", Some(b"new"))
                .is_err()
        );
        for key in [".Ordered", "-Removed"] {
            let scalar = Scalar { key, ..slot() };
            assert!(scalar.patch(b"[Slots]\n", Some(b"new")).is_err());
        }
        assert!(
            slot()
                .patch(b"[Other]\nOther=continued\\", Some(b"new"))
                .is_err()
        );
    }

    #[test]
    fn ladder_slots_round_trip_between_initialized_native_files() {
        let mut linux = b"; local Linux binding\n[Controls]\nFire=Space\n[UTMenu.SlotWindow]\nSaves[0]=level-two\nSaves[4]=last-slot\n".to_vec();
        let local = b"\xef\xbb\xbf; Windows settings\r\n[Controls]\r\nFire=Mouse1\r\n";
        let mut windows = local.to_vec();
        let transfer = |from: &[u8], to: &mut Vec<u8>| {
            for index in 0..5 {
                let key = format!("Saves[{index}]");
                let property = Scalar {
                    section: "UTMenu.SlotWindow",
                    key: &key,
                    ..slot()
                };
                *to = property.patch(to, property.read(from).unwrap()).unwrap();
            }
        };
        transfer(&linux, &mut windows);
        assert!(windows.starts_with(local));
        let appended = std::str::from_utf8(&windows[local.len()..]).unwrap();
        let mut lines = appended.split_terminator("\r\n");
        assert_eq!(lines.next(), Some("[UTMenu.SlotWindow]"));
        let mut slots: Vec<_> = lines.collect();
        slots.sort_unstable();
        assert_eq!(slots, ["Saves[0]=level-two", "Saves[4]=last-slot"]);
        let first = Scalar {
            section: "UTMenu.SlotWindow",
            key: "Saves[0]",
            ..slot()
        };
        windows = first.patch(&windows, Some(b"level-three")).unwrap();
        transfer(&windows, &mut linux);
        assert_eq!(linux, b"; local Linux binding\n[Controls]\nFire=Space\n[UTMenu.SlotWindow]\nSaves[0]=level-three\nSaves[4]=last-slot\n");
    }

    #[test]
    fn rejects_ambiguities_without_modifying_input() {
        for ini in [
            "[Slots]\nSlot[0]=a\nslot[0]=b",
            "[Slots]\n[slots]",
            "[Slots]\nSlot[0]=a ;comment",
            "[Slots]\nOther=continued\\\n",
            "[Slots]\rSlot[0]=a",
        ] {
            assert!(slot().read(ini.as_bytes()).is_err());
        }
        assert!(slot().read(&[0xff]).is_err());
        for value in ["x\ny", " x", "x#y", "x\\"] {
            assert!(
                slot()
                    .patch(b"[Slots]\nSlot[0]=ok", Some(value.as_bytes()))
                    .is_err()
            );
        }
    }
}

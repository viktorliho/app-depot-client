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

    fn locate(&self, bytes: &[u8]) -> Result<Option<Location>, &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "INI must be UTF-8")?;
        let content = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut offset = text.len() - content.len();
        let mut selected = false;
        let mut seen_section = false;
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
                if selected && seen_section {
                    return Err("Repeated selected INI section");
                }
                seen_section |= selected;
            } else if selected && !trimmed.is_empty() && !trimmed.starts_with([';', '#']) {
                let (name, value) = body
                    .split_once('=')
                    .ok_or("Unsupported INI property or continuation")?;
                if body.ends_with('\\') {
                    return Err("Unsupported INI continuation");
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
        Ok(found)
    }

    pub fn read<'a>(&self, bytes: &'a [u8]) -> Result<Option<&'a [u8]>, &'static str> {
        Ok(self.locate(bytes)?.map(|loc| &bytes[loc.value]))
    }

    /// None is an explicit tombstone. An absent property cannot be synthesized.
    pub fn patch(&self, bytes: &[u8], replacement: Option<&[u8]>) -> Result<Vec<u8>, &'static str> {
        let Some(loc) = self.locate(bytes)? else {
            return if replacement.is_none() {
                Ok(bytes.to_vec())
            } else {
                Err("Initialize the missing INI property in the application")
            };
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
        assert!(slot().patch(&deleted, Some(b"")).is_err());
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

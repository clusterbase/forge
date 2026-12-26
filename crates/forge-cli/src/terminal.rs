use std::io::Write;

pub(super) fn timestamp(seconds: i64, entity: &str) -> std::io::Result<jiff::Timestamp> {
    jiff::Timestamp::from_second(seconds)
        .map_err(|_| std::io::Error::other(format!("Forge returned an invalid {entity} timestamp")))
}

pub(super) fn write_safe_text(output: &mut impl Write, value: &str) -> std::io::Result<()> {
    for character in value.chars() {
        if (character.is_control() && !matches!(character, '\n' | '\t'))
            || is_bidirectional_control(character)
        {
            write!(output, "\\u{{{:x}}}", u32::from(character))?;
        } else {
            write!(output, "{character}")?;
        }
    }
    Ok(())
}

pub(super) const fn is_bidirectional_control(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

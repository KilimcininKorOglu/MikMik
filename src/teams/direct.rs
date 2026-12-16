use std::sync::LazyLock;

use regex::Regex;

use super::mailbox;

const FROM: &str = "user";

static ADDRESSED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^@([A-Za-z0-9_-]+)\s+(.+)$").expect("direct message pattern"));

#[derive(Debug, PartialEq, Eq)]
pub struct Direct {
    pub recipient: String,
    pub message: String,
}

pub fn parse(text: &str) -> Option<Direct> {
    let captures = ADDRESSED.captures(text)?;
    let message = captures.get(2)?.as_str().trim();
    (!message.is_empty()).then(|| Direct { recipient: captures[1].to_string(), message: message.to_string() })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    WriteFailed,
}

pub fn deliver(direct: &Direct) -> Option<Delivery> {
    let team = super::current_team()?;
    super::member_by_name(&direct.recipient)?;
    let sent = mailbox::write(&direct.recipient, &team, &mailbox::Message::new(FROM, direct.message.as_str())).is_some();
    Some(if sent { Delivery::Sent } else { Delivery::WriteFailed })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn direct(recipient: &str, message: &str) -> Option<Direct> {
        Some(Direct { recipient: recipient.into(), message: message.into() })
    }

    #[test]
    fn only_an_addressed_line_with_a_message_is_direct() {
        assert_eq!(parse("@researcher look at the logs"), direct("researcher", "look at the logs"));
        assert_eq!(parse("@ux-team_2  first line\nsecond line  "), direct("ux-team_2", "first line\nsecond line"));
        assert_eq!(parse("@bob\nhi"), direct("bob", "hi"));
        assert_eq!(parse("@bob"), None);
        assert_eq!(parse("@bob    "), None);
        assert_eq!(parse(" @bob hi"), None);
        assert_eq!(parse("@bob.smith hi"), None);
        assert_eq!(parse("hi @bob"), None);
    }
}

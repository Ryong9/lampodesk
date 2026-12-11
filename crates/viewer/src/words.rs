//! What the viewer says about files, in the user's language.
//!
//! The reasons a transfer fails come in English, from this viewer or from
//! the host; the host's are fixed sentences of the protocol's peers, not for a person to read
//! as they are. The ones known here are put into Korean; one not known (a newer host's, or an
//! operating system's error) is shown as it came.

/// Whether to speak Korean: unless `LAMPODESK_LANG=en`. The file panel also needs a Korean font,
/// and once it is up its choice is the one to follow: see `OverlayUi::korean`.
pub fn korean() -> bool {
    std::env::var("LAMPODESK_LANG").ok().as_deref() != Some("en")
}

/// What happened to a file, for the title bar. A file asked of the host has no name until the
/// host offers it: an empty name is said as "a file from the remote PC".
#[derive(Debug, Clone)]
pub enum Notice {
    HostIdChanged(String, String),
    Sending(String),
    Sent(String),
    Receiving(String),
    Received(String),
    Failed(String, String),
}

impl Notice {
    pub fn say(&self, korean: bool) -> String {
        let named = |name: &str| match (name.is_empty(), korean) {
            (false, _) => name.to_string(),
            (true, true) => "원격 PC의 파일".to_string(),
            (true, false) => "the remote file".to_string(),
        };
        match (self, korean) {
            (Notice::HostIdChanged(old, new), true) => format!("신뢰하는 PC의 ID 변경 · {old} → {new}"),
            (Notice::HostIdChanged(old, new), false) => format!("Trusted PC ID changed · {old} → {new}"),
            (Notice::Sending(name), true) => format!("{name} 보내는 중…"),
            (Notice::Sent(name), true) => format!("{name} 보냄"),
            (Notice::Receiving(name), true) => format!("{name} 받는 중…"),
            (Notice::Received(name), true) => format!("{name} 받음"),
            (Notice::Failed(name, reason), true) => format!("{} 실패: {}", named(name), reason_in(reason, true)),
            (Notice::Sending(name), false) => format!("sending {name}…"),
            (Notice::Sent(name), false) => format!("sent {name}"),
            (Notice::Receiving(name), false) => format!("receiving {name}…"),
            (Notice::Received(name), false) => format!("received {name}"),
            (Notice::Failed(name, reason), false) => format!("{} failed: {reason}", named(name)),
        }
    }
}

/// A reason a transfer failed, as the user reads it.
pub fn reason_in(reason: &str, korean: bool) -> String {
    if !korean {
        return reason.to_string();
    }
    let known = match reason {
        // The host's: who may have its files, and when.
        "file transfer is disabled on this host" => "원격 PC에서 파일 전송이 꺼져 있습니다",
        "this host gives its files only to a viewer that may control it" => {
            "원격 PC가 제어를 허용한 뷰어에게만 파일을 줍니다"
        }
        "nobody is signed in at this host" => "원격 PC에 로그인한 사용자가 없습니다",
        "the host could not find the Downloads folder" => "원격 PC의 다운로드 폴더를 찾지 못했습니다",
        "the host could not write as the signed-in user" => "원격 PC에서 로그인한 사용자 권한으로 쓰지 못했습니다",
        "the host could not open the file" => "원격 PC가 파일을 열지 못했습니다",
        // The host's: about the dialog to choose a file, and the file chosen.
        "no file was chosen" => "파일을 고르지 않았습니다",
        "no file was chosen in time" => "시간 안에 파일을 고르지 않았습니다",
        "the host cannot show a file dialog now" => "원격 PC가 지금은 파일 선택 창을 띄울 수 없습니다 (잠금 화면이나 UAC 창일 때)",
        "this host cannot pick files yet" => "이 원격 PC는 아직 파일 고르기를 지원하지 않습니다",
        "a file dialog is already open on the host" => "원격 PC에 파일 선택 창이 이미 떠 있습니다",
        "it is not there any more" => "더 이상 없습니다",
        "access is denied" => "접근 권한이 없습니다",
        // Either side's, about the transfer.
        "too many transfers in progress" => "동시에 주고받을 수 있는 파일 수를 넘었습니다",
        "duplicate transfer id" => "같은 전송 번호가 이미 있습니다",
        "file is too large" => "파일이 너무 큽니다",
        "more data than announced" => "알린 크기보다 많은 데이터가 왔습니다",
        "checksum mismatch" => "받은 내용이 원본과 다릅니다",
        "cancelled" => "취소됨",
        "the session ended" | "the session ended before the file was whole" => "세션이 끝났습니다",
        "the host did not answer" | "the other side did not answer" => "원격 PC가 응답하지 않습니다",
        "the other side did not confirm the transfer" => "원격 PC가 전송 완료를 확인해 주지 않았습니다",
        "this viewer does not accept files from the host" => "이 뷰어는 원격 PC가 보내는 파일을 받지 않습니다",
        "there is no file channel" => "파일 통로가 아직 열리지 않았습니다",
        "the file changed while it was being sent" => "보내는 동안 파일이 바뀌었습니다",
        "the file could not be read" => "파일을 읽지 못했습니다",
        "nothing came from the host for a while" => "원격 PC에서 한동안 아무것도 오지 않았습니다",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    // Those that carry a detail after a fixed start.
    for (start, korean) in [
        ("cannot create the file: ", "파일을 만들 수 없습니다: "),
        ("cannot finish the file: ", "파일을 마무리할 수 없습니다: "),
        ("write failed: ", "쓰기 실패: "),
        ("incomplete: ", "덜 받음: "),
    ] {
        if let Some(rest) = reason.strip_prefix(start) {
            return format!("{korean}{rest}");
        }
    }
    if let Some(inner) = reason.strip_prefix("the host stopped sending (").and_then(|r| r.strip_suffix(')')) {
        return format!("원격 PC가 보내기를 멈췄습니다 ({})", reason_in(inner, true));
    }
    reason.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_reasons_are_said_in_korean_and_others_as_they_came() {
        assert_eq!(reason_in("access is denied", true), "접근 권한이 없습니다");
        assert_eq!(reason_in("access is denied", false), "access is denied");
        assert_eq!(reason_in("write failed: disk full", true), "쓰기 실패: disk full");
        assert_eq!(reason_in("the host stopped sending (cancelled)", true), "원격 PC가 보내기를 멈췄습니다 (취소됨)");
        assert_eq!(
            reason_in("the host stopped sending (the file could not be read)", true),
            "원격 PC가 보내기를 멈췄습니다 (파일을 읽지 못했습니다)"
        );
        assert_eq!(reason_in("something new", true), "something new");
        assert_eq!(Notice::Failed("a.txt".into(), "cancelled".into()).say(true), "a.txt 실패: 취소됨");
        assert_eq!(Notice::Failed(String::new(), "no file was chosen".into()).say(true), "원격 PC의 파일 실패: 파일을 고르지 않았습니다");
    }
}

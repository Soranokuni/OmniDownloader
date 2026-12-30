use super::*;
use crate::probe::{AudioStream, ScanType, VideoStream};

const PAGE: &str = "https://player.example-video.test/player?slug=mia-efevremeni-giorti";
const STREAM: &str = "https://cdn.example-video.test/x/playlist.m3u8";

fn player<'a>() -> PlayerEvidence<'a> {
    PlayerEvidence { auto_approve: true, host: HostStanding::Unknown, page: PAGE, stream: STREAM, frame_pages: &[], picture_only: &[], page_on_other_articles: false, video_ads: false }
}

fn hold(why: Why) -> Decision {
    Decision::Hold(Some(why))
}

#[test]
fn an_unknown_player_that_names_its_video_delivers_by_itself() {
    assert_eq!(judge_player(&player()), Decision::Auto { min_secs: 5 });
    assert_eq!(judge_player(&PlayerEvidence { video_ads: true, ..player() }), Decision::Auto { min_secs: 32 });
}

#[test]
fn a_rejected_player_waits_although_everything_else_is_good() {
    let e = PlayerEvidence { host: HostStanding::Rejected, ..player() };
    assert_eq!(judge_player(&e), hold(Why::RejectedBefore));
    assert_eq!(judge_player(&PlayerEvidence { auto_approve: false, ..e }), hold(Why::RejectedBefore));
}

#[test]
fn an_approved_player_delivers_as_before_except_a_picture_without_its_sound() {
    let several = ["https://another.example/e/1".to_string()];
    let e = PlayerEvidence { host: HostStanding::Approved, page: "https://player.example-video.test/player", frame_pages: &several, ..player() };
    assert_eq!(judge_player(&e), Decision::Auto { min_secs: 0 }, "neither the address nor the other players are asked about");
    assert_eq!(judge_player(&PlayerEvidence { video_ads: true, ..e }), Decision::Auto { min_secs: 32 });
    let bare = [STREAM.to_string()];
    assert_eq!(judge_player(&PlayerEvidence { picture_only: &bare, ..e }), hold(Why::PictureOnly));
}

#[test]
fn with_auto_approve_off_only_an_approved_player_delivers() {
    let off = PlayerEvidence { auto_approve: false, ..player() };
    assert_eq!(judge_player(&off), Decision::Hold(None));
    let approved = PlayerEvidence { host: HostStanding::Approved, ..off };
    assert_eq!(judge_player(&approved), Decision::Auto { min_secs: 0 });
    assert_eq!(judge_player(&PlayerEvidence { video_ads: true, ..approved }), Decision::Auto { min_secs: 32 });
}

#[test]
fn a_player_page_of_other_articles_too_waits_unless_its_host_is_approved() {
    // Checked before the other players of the article, which would hold it with another reason.
    let other = ["https://another.example/embed/KK6chsbb8dZc".to_string()];
    let e = PlayerEvidence { page_on_other_articles: true, ..player() };
    assert_eq!(judge_player(&e), hold(Why::NoId), "its address names one video");
    assert_eq!(judge_player(&PlayerEvidence { frame_pages: &other, ..e }), hold(Why::NoId));
    let bare = [STREAM.to_string()];
    assert_eq!(judge_player(&PlayerEvidence { picture_only: &bare, ..e }), hold(Why::PictureOnly));
    assert_eq!(judge_player(&PlayerEvidence { host: HostStanding::Approved, ..e }), Decision::Auto { min_secs: 0 });
}

#[test]
fn a_store_that_does_not_answer_holds() {
    for auto_approve in [true, false] {
        assert_eq!(judge_player(&PlayerEvidence { auto_approve, host: HostStanding::Unreadable, ..player() }), Decision::Hold(None));
    }
}

#[test]
fn an_unknown_players_doubts_hold_with_their_reason() {
    let bare = [STREAM.to_string()];
    assert_eq!(judge_player(&PlayerEvidence { picture_only: &bare, ..player() }), hold(Why::PictureOnly));
    let other = [PAGE.to_string(), "https://another.example/embed/KK6chsbb8dZc".to_string()];
    assert_eq!(judge_player(&PlayerEvidence { frame_pages: &other, ..player() }), hold(Why::SeveralPlayers));
    let same_host = [PAGE.to_string(), "https://player.example-video.test/player?slug=alli-efevremeni-giorti".to_string()];
    assert_eq!(judge_player(&PlayerEvidence { frame_pages: &same_host, ..player() }), Decision::Auto { min_secs: 5 });
    assert_eq!(judge_player(&PlayerEvidence { page: "https://player.example-video.test/player", ..player() }), hold(Why::NoId));
}

#[test]
fn an_address_names_one_video_only_with_an_id_or_a_slug() {
    for named in [
        "/player?slug=magikh-bradia-sto-paidwn",
        "/embed/KK6chsbb8dZc",
        "/player/ZTA4Mzc1MWMtYzJi",
        "/p/500/sp/50000/embedIframeJs/uiconf_id/5000001?entry_id=1_ab12cd34",
        "/embed?video_id=48213",
        "/watch?v=dQw4w9WgXcQ",
        "/v/%CE%BC%CE%AF%CE%B1-%CE%BC%CE%B5%CE%B3%CE%AC%CE%BB%CE%B7-%CE%B3%CE%B9%CE%BF%CF%81%CF%84%CE%AE",
        "/e/3f2a91bc-77de-4c10-9a2b-5d6e7f809a1b",
        "/clips/abc123def.html",
        "/player?slug=drone-show-sto-paidwn",
        "/p/1234567/sp/123456700/embedIframeJs/uiconf_id/5000001/partner_id/1234567?entry_id=1_ab12cd34",
        "/channel/ert12345/magikh-bradia-sto-paidwn",
        "/player?channel=ert12345&id=48213",
    ] {
        assert!(names_one_video(&format!("https://player.example-video.test{named}")), "{named}");
    }
    for bare in [
        "",
        "/player",
        "/embed/live",
        "/player?autoplay=1&width=640",
        "/widget?ref=news-site-home-page",
        "/embed/640x360",
        "/player?size=1280x720",
        "/player/v2/embed?v=20250101&ver=6.4.21",
        "/player_api_v2.html",
        "/html5player/EmbedPlayer",
        "/player?utm_campaign=mia-megali-giorti&fbclid=IwAR0abc123def456",
        "/player?parent=https%3A%2F%2Fnews.example%2Farthro%2F1234567",
        "/player?host=www.news12345.example",
        "/player?bgcolor=ff0000&cb=1767100000",
        "/player?channel=ert12345",
        "/player?publisherId=123456",
        "/player?publisher_id=123456&playlist-id=48213",
        "/embed/playlist/12345",
        "/Channel/ert12345",
        "/widget?site=crete-news-portal",
        "/p/1234567/sp/123456700/embedIframeJs/uiconf_id/5000001/partner_id/1234567",
        "/p/1234567/embedPlaykitJs/uiconf_id/5000001?wid=_1234567&uiconf_id=5000001",
    ] {
        assert!(!names_one_video(&format!("https://player.example-video.test{bare}")), "{bare}");
    }
    assert!(!names_one_video("https://player1234567.example-video.test/player"), "the host is no id");
    assert!(!names_one_video("not an address"));
}

fn repaired() -> RepairEvidence {
    RepairEvidence {
        auto_approve: true,
        after_approvals: 5,
        stored_recipe: true,
        by_model: false,
        wrong_before: false,
        recipe_rejected: false,
        already_queued: false,
        checks_ok: true,
        in_article: Some(true),
        length_matched: true,
        only_verified: false,
        ad_media: true,
        duration_secs: 12.0,
    }
}

#[test]
fn a_repaired_video_goes_by_itself_only_with_every_proof() {
    assert_eq!(judge_repaired(&repaired()), Decision::Auto { min_secs: 5 }, "the page states its length");
    let held = [
        (RepairEvidence { auto_approve: false, ..repaired() }, Why::Recipe),
        (RepairEvidence { after_approvals: 0, ..repaired() }, Why::Recipe),
        (RepairEvidence { stored_recipe: false, ..repaired() }, Why::Recipe),
        (RepairEvidence { by_model: true, ..repaired() }, Why::Llm),
        (RepairEvidence { wrong_before: true, ..repaired() }, Why::WrongBefore),
        (RepairEvidence { recipe_rejected: true, ..repaired() }, Why::Recipe),
        (RepairEvidence { already_queued: true, ..repaired() }, Why::Recipe),
        (RepairEvidence { checks_ok: false, ..repaired() }, Why::Recipe),
        (RepairEvidence { in_article: Some(false), ..repaired() }, Why::Recipe),
        (RepairEvidence { in_article: None, ..repaired() }, Why::Recipe),
    ];
    for (e, why) in held {
        assert_eq!(judge_repaired(&e), hold(why), "{e:?}");
    }
}

#[test]
fn a_repaired_video_of_no_stated_length_must_be_the_only_one_and_no_advertisement() {
    let alone = RepairEvidence { length_matched: false, only_verified: true, ad_media: false, duration_secs: 31.5, ..repaired() };
    assert_eq!(judge_repaired(&alone), Decision::Auto { min_secs: 32 });
    for e in [
        RepairEvidence { only_verified: false, ..alone },
        RepairEvidence { ad_media: true, ..alone },
        RepairEvidence { duration_secs: 31.0, ..alone },
        RepairEvidence { duration_secs: f64::NAN, ..alone },
        RepairEvidence { in_article: None, ..alone },
        RepairEvidence { checks_ok: false, ..alone },
    ] {
        assert_eq!(judge_repaired(&e), hold(Why::Recipe), "{e:?}");
    }
}

fn source(secs: f64, sound: bool) -> SourceProbe {
    SourceProbe {
        duration_secs: secs,
        size_bytes: 1,
        video: VideoStream {
            index: 0,
            codec: "h264".into(),
            width: 1920,
            height: 1080,
            fps: 25.0,
            scan: ScanType::Progressive,
            pix_fmt: None,
            duration_secs: None,
        },
        audio: sound.then(|| AudioStream { index: 1, codec: "aac".into(), channels: 2, channel_layout: None, sample_rate: 48000, language: None, is_default: true }),
        audio_stream_count: usize::from(sound),
        container: String::new(),
        start_secs: None,
        first_video_index: Some(0),
    }
}

#[test]
fn a_silent_short_or_unmeasured_file_is_not_delivered_by_itself() {
    assert_eq!(judge_source(&source(60.0, true), 5), None);
    assert_eq!(judge_source(&source(60.0, false), 5), Some(Why::NoSound));
    assert_eq!(judge_source(&source(4.9, true), 5), Some(Why::Short));
    assert_eq!(judge_source(&source(5.0, true), 5), None);
    assert_eq!(judge_source(&source(31.9, true), 32), Some(Why::Short));
    for unknown in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(judge_source(&source(unknown, true), 0), Some(Why::Short), "{unknown}");
    }
    // Sound that goes on after a picture of two seconds.
    let mut s = source(60.0, true);
    s.video.duration_secs = Some(2.0);
    assert_eq!(judge_source(&s, 5), Some(Why::Short));
}

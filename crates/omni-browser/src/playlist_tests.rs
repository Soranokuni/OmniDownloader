use super::*;

const MASTER: &str = "#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"a, URI=no\",DEFAULT=YES,URI=\"audio/audio.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=1400000,RESOLUTION=854x480,AUDIO=\"audio\"
480p/video.m3u8

#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"audio\"
https://other.example/id/1080p/video.m3u8?x=1#f
";

#[test]
fn a_master_names_its_variants_and_its_sound_against_the_final_address() {
    let want = Playlist::Master {
        children: vec![
            "https://cdn.example/id/audio/audio.m3u8".into(),
            "https://cdn.example/id/480p/video.m3u8".into(),
            "https://other.example/id/1080p/video.m3u8?x=1".into(),
        ],
        audio: vec!["https://cdn.example/id/audio/audio.m3u8".into()],
    };
    for text in [MASTER.to_string(), format!("\u{feff}{MASTER}"), format!("\r\n \n{}", MASTER.replace('\n', "\r\n"))] {
        assert_eq!(classify(&text, "https://cdn.example/id/playlist.m3u8?t=1"), want);
    }
}

#[test]
fn a_media_playlist_and_a_page_are_no_masters() {
    let media = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nvideo0.ts\n#EXT-X-ENDLIST\n";
    assert_eq!(classify(media, "https://cdn.example/id/480p/video.m3u8"), Playlist::Media);
    for text in ["<!doctype html><p>#EXTM3U\n#EXT-X-STREAM-INF:\na.m3u8</p>", "", "{\"u\":\"a.m3u8\"}"] {
        assert_eq!(classify(text, "https://cdn.example/x"), Playlist::NotPlaylist, "{text}");
    }
}

#[test]
fn another_id_is_another_playlist_and_another_signature_is_not() {
    let k = address_key;
    assert_eq!(k("https://c.example/a/v.m3u8?token=1&id=7#x"), k("https://c.example/a/v.m3u8?id=7&token=2"));
    assert_ne!(k("https://c.example/a/v.m3u8?id=7"), k("https://c.example/a/v.m3u8?id=8"));
    assert_ne!(k("https://c.example/a/v.m3u8"), k("https://c.example/b/v.m3u8"));
}

#[test]
fn a_master_takes_only_its_own_of_two_that_differ_in_a_signature_like_id() {
    let (a, b) = ("https://c.example/v.m3u8?hash=A".to_string(), "https://c.example/v.m3u8?hash=B".to_string());
    let group = Group { streams: vec![a.clone(), b], ..Default::default() };
    assert_eq!(named_by(std::slice::from_ref(&a), &group, &HashMap::new()), std::slice::from_ref(&a));
    let alone = Group { streams: vec!["https://c.example/v.m3u8?hash=C".into()], ..Default::default() };
    assert_eq!(named_by(&[a], &alone, &HashMap::new()), ["https://c.example/v.m3u8?hash=C"], "signed anew");
}

#[test]
fn only_a_playlist_that_is_all_sound_is_sound() {
    for u in ["audio/audio.m3u8", "id/audio_128k.m3u8", "id/audio/eng.m3u8", "id/audio1/index.m3u8"] {
        assert!(audio_name(&format!("https://c.example/{u}")), "{u}");
    }
    for u in ["480p/video.m3u8", "audio/video.m3u8", "leaked-audio-mayor/playlist.m3u8", "audiovisual/index.m3u8", "leaked-audio.m3u8"] {
        assert!(!audio_name(&format!("https://c.example/{u}")), "{u}");
    }
    assert!(audio_only("https://c.example/x/1.m3u8", "#EXTM3U\n#EXTINF:4,\na.aac?x=1\n"));
    assert!(!audio_only("https://c.example/x/1.m3u8", "#EXTM3U\n#EXTINF:4,\na.ts\n"));
    assert!(beside("https://c.example/id/480p/video.m3u8", "https://c.example/id/audio/audio.m3u8"));
    assert!(!beside("https://c.example/two/480p/video.m3u8", "https://c.example/id/audio/audio.m3u8"));
}

const MEDIA: &str = "#EXTM3U\n#EXTINF:4,\n0.ts\n";

/// A local site: `/hang*` never answers, `texts` by path, else 404; the paths it was asked for,
/// each with its referer and whether a cookie came.
async fn site(texts: &'static [(&'static str, &'static str)]) -> (String, CidrSet, std::sync::Arc<std::sync::Mutex<Vec<(String, String, bool)>>>) {
    use axum::http::{header, HeaderMap, StatusCode, Uri};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        log.lock().unwrap().push((uri.path().to_string(), referer, headers.contains_key(header::COOKIE)));
        async move {
            if uri.path().starts_with("/hang") {
                std::future::pending::<()>().await;
            }
            match texts.iter().find(|(p, _)| *p == uri.path()) {
                Some((_, t)) => (StatusCode::OK, *t),
                None => (StatusCode::NOT_FOUND, ""),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, CidrSet::parse(&["127.0.0.0/8".to_string()]).unwrap(), seen)
}

fn group(base: &str, streams: &[&str], hints: &[&str]) -> Group {
    let full = |l: &[&str]| l.iter().map(|p| format!("{base}{p}")).collect::<Vec<_>>();
    Group { referer: format!("{base}/player?slug=x#top"), page: false, streams: full(streams), hints: full(hints), asked: full(streams) }
}

/// One address that never answers costs neither the others nor the later steps their turn, and
/// the whole search ends in its time.
#[tokio::test]
async fn an_address_that_never_answers_does_not_stop_the_search() {
    crate::adblock::UnifiedAdBlocker::init(tempfile::tempdir().unwrap().path().to_path_buf());
    let (base, allow, seen) = site(&[("/id/480p/video.m3u8", MEDIA), ("/api/video", MASTER_ROOTED)]).await;
    let g = group(&base, &["/hang.m3u8", "/id/480p/video.m3u8"], &["/hang/hint", "/api/video"]);
    let started = Instant::now();
    let found = find_masters(&HttpFetcher::new(), &allow, &[g], Duration::from_secs(60)).await;
    assert_eq!(found.masters, [(format!("{base}/api/video"), vec![format!("{base}/id/480p/video.m3u8")])]);
    assert!(started.elapsed() < Duration::from_millis(4600), "{:?}", started.elapsed());
    let seen = seen.lock().unwrap().clone();
    assert!(seen.iter().all(|(_, referer, cookie)| *referer == format!("{base}/player?slug=x") && !cookie), "{seen:?}");
}

const MASTER_ROOTED: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n/id/480p/video.m3u8\n";

/// The limits, and that nothing learned is nothing changed; no `.m3u8`, no request.
#[tokio::test]
async fn the_search_is_bounded_and_asks_nothing_without_a_candidate() {
    crate::adblock::UnifiedAdBlocker::init(tempfile::tempdir().unwrap().path().to_path_buf());
    let (base, allow, seen) = site(&[("/v/1.m3u8", MEDIA), ("/v/2.m3u8", MEDIA)]).await;
    let none = group(&base, &[], &["/api/video"]);
    assert_eq!(find_masters(&HttpFetcher::new(), &allow, &[none], SEARCH_LIMIT).await, Masters::default());
    assert!(seen.lock().unwrap().is_empty());
    let streams: Vec<String> = (1..30).map(|i| format!("/v/{i}.m3u8")).collect();
    let hints: Vec<String> = (1..30).map(|i| format!("/api/{i}")).collect();
    let as_str = |l: &[String]| l.iter().map(|s| Box::leak(s.clone().into_boxed_str()) as &str).collect::<Vec<_>>();
    let many = group(&base, &as_str(&streams), &as_str(&hints));
    assert_eq!(find_masters(&HttpFetcher::new(), &allow, &[many], SEARCH_LIMIT).await, Masters::default());
    assert_eq!(seen.lock().unwrap().len(), MAX_FETCHES);
    // The strict rule holds for whatever the page names: an internal address is not asked.
    seen.lock().unwrap().clear();
    let inside = group(&base, &["/v/1.m3u8"], &[]);
    find_masters(&HttpFetcher::new(), &CidrSet::default(), &[inside], SEARCH_LIMIT).await;
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_header_file_is_a_piece_and_a_ranged_file_is_the_video() {
    let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nvideo0.m4s\n";
    assert_eq!(header_files(text, "https://c.example/id/480p/video.m3u8"), ["https://c.example/id/480p/init.mp4"]);
    let ranged = "#EXTM3U\n#EXT-X-MAP:URI=\"film.mp4\",BYTERANGE=\"800@0\"\n#EXT-X-BYTERANGE:9@800\nfilm.mp4\n";
    assert!(header_files(ranged, "https://c.example/id/video.m3u8").is_empty());
    let whole = "#EXTM3U\n#EXT-X-MAP:URI=\"film.mp4\"\n#EXT-X-BYTERANGE:900@800\n#EXTINF:4,\nfilm.mp4\n";
    assert!(header_files(whole, "https://c.example/id/video.m3u8").is_empty(), "the video itself");
}

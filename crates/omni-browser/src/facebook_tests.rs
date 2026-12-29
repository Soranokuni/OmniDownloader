//! P25.3: a Facebook post's album, on invented pages with invented numbers. No network.

use super::*;
use std::sync::{Arc, Mutex};

use reqwest::ResponseBuilderExt;
use serde_json::json;

const GROUP_POST: &str = "https://www.facebook.com/groups/seedgroup/permalink/700/";

fn media(kind: &str, id: &str) -> Value {
    json!({ "media": { "__typename": kind, "id": id } })
}

fn photo(id: &str) -> Value {
    media("Photo", id)
}

fn video(id: &str) -> Value {
    media("Video", id)
}

/// The attachments of a post with an album: `nodes` of its `count` items.
fn album(post_id: &str, count: u32, nodes: Vec<Value>) -> Value {
    json!([{ "media": nodes.first().map(|n| n["media"].clone()), "styles": { "attachment": {
        "mediaset_token": format!("pcb.{post_id}"), "all_subattachments": { "count": count, "nodes": nodes } } } }])
}

fn story(post_id: &str, attachments: Value) -> Value {
    json!({ "__typename": "Story", "post_id": post_id, "attachments": attachments, "attached_story": null })
}

/// The part of a page that shows `node`, as deep in it as Facebook puts it.
fn shown_node(node: Value) -> Value {
    json!({ "require": [["ScheduledServerJS", "handle", null, [{ "__bbox": { "require": [["RelayPrefetchedStreamCache", "next", [],
        ["adp_Seed", { "__bbox": { "complete": true, "result": { "data": { "node_v2": node } } } }]]] } }]]] })
}

fn media_page(nodes: &[Value]) -> String {
    let edges: Vec<Value> = nodes.iter().map(|n| json!({ "node": n["media"] })).collect();
    html(&[json!({ "result": { "data": { "album": { "media": { "edges": edges } } } } })])
}

fn html(blocks: &[Value]) -> String {
    let scripts: String =
        blocks.iter().map(|b| format!(r#"<script type="application/json" data-content-len="9" data-sjs>{b}</script>"#)).collect();
    format!("<!DOCTYPE html><html><head><script>var a = 1 < 2;</script></head><body><div>Κείμενο</div>{scripts}</body></html>")
}

/// Reads `url` from a site with `pages` (an address starting with the first part gets the
/// second); the addresses asked for come back too.
async fn read(url: &str, pages: &[(&str, String)]) -> (PostRead, Vec<String>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let got = read_post_with(url, |u| {
        asked.lock().unwrap().push(u.clone());
        let body = pages.iter().find(|(at, _)| u.starts_with(at)).map(|(_, b)| b.clone());
        async move { body.map(|b| answer(200, &u, b)) }
    })
    .await;
    let asked = asked.lock().unwrap().clone();
    (got, asked)
}

/// An answer that ended at `landed`.
fn answer(status: u16, landed: &str, body: String) -> reqwest::Response {
    axum::http::Response::builder().status(status).url(Url::parse(landed).unwrap()).body(body).unwrap().into()
}

async fn read_page(blocks: &[Value]) -> PostRead {
    read(GROUP_POST, &[("https://www.facebook.com/groups/", html(blocks))]).await.0
}

fn watches(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| format!("https://www.facebook.com/watch?v={id}")).collect()
}

fn first_five() -> Vec<Value> {
    vec![photo("11"), video("12"), photo("13"), photo("14"), photo("15")]
}

const MEDIA_SET: &str = "https://www.facebook.com/media/set/?set=pcb.700&type=3";

/// The reported shape: 8 items, 5 of them on the page, a video among the other 3.
#[tokio::test]
async fn an_album_in_a_group_is_read_whole_and_in_order() {
    let post = story("700", album("700", 8, first_five()));
    let mut all = first_five();
    all.extend([photo("16"), video("17"), photo("18")]);
    // The same post again, as the page repeats it.
    let again = json!({ "result": { "data": { "node": { "comet_sections": { "content": { "story": post.clone() } } } } } });
    let pages = [("https://www.facebook.com/groups/", html(&[again, shown_node(post)])), (MEDIA_SET, media_page(&all))];
    let (got, asked) = read("https://m.facebook.com/groups/seedgroup/permalink/700/?comment_id=5&mibextid=x", &pages).await;
    assert_eq!(got, PostRead::Album { videos: watches(&["12", "17"]), items: 8, unseen: 0 });
    assert_eq!(asked, [GROUP_POST, MEDIA_SET], "the post without tracking, then its media set");
}

#[tokio::test]
async fn an_album_the_page_names_whole_costs_one_request() {
    let blocks = [shown_node(story("700", album("700", 3, vec![video("12"), photo("13"), video("14")])))];
    let (got, asked) = read(GROUP_POST, &[("https://www.facebook.com/", html(&blocks))]).await;
    assert_eq!(got, PostRead::Album { videos: watches(&["12", "14"]), items: 3, unseen: 0 });
    assert_eq!(asked.len(), 1);
}

/// Never another story's video: a comment and a second post carry longer albums than the post.
#[tokio::test]
async fn a_video_of_a_comment_or_of_another_post_is_not_taken() {
    let nine = |n: u32| album("1", 9, (0..9).map(|i| video(&format!("{n}{i}"))).collect());
    let mut post = story("700", album("700", 2, vec![photo("11"), video("12")]));
    // The comment says the post's own number, so only its kind tells it apart.
    let comment = json!({ "__typename": "Comment", "post_id": "700", "attachments": nine(8), "story": story("700", nine(7)) });
    post["feedback"] = json!({ "comments": { "edges": [{ "node": comment }] } });
    let other = json!({ "data": { "units": [story("701", nine(6))] } });
    let want = PostRead::Album { videos: watches(&["12"]), items: 2, unseen: 0 };
    assert_eq!(read_page(&[other.clone(), shown_node(post.clone())]).await, want);
    assert_eq!(read_page(&[shown_node(post.clone()), other.clone()]).await, want);
    // A link that does not say the number: the post the page was made for, not the others.
    let (got, _) = read("https://www.facebook.com/share/p/SeedCode1/", &[("https://www.facebook.com/", html(&[other, shown_node(post)]))]).await;
    assert_eq!(got, want);
}

#[tokio::test]
async fn a_page_without_the_post_that_was_asked_for_is_not_known() {
    let other = shown_node(story("701", album("701", 1, vec![video("12")])));
    assert_eq!(read_page(&[other]).await, PostRead::Unknown, "never «the only post there is»");
    assert_eq!(read_page(&[]).await, PostRead::Unknown);
    assert_eq!(read("https://www.facebook.com/watch/?v=5", &[("https://", html(&[]))]).await, (PostRead::Unknown, vec![]));
}

#[tokio::test]
async fn a_link_without_a_number_is_read_only_when_the_page_shows_one_post() {
    let url = "https://www.facebook.com/seedpage/posts/pfbid0SeedSeed";
    let one = shown_node(story("700", album("700", 1, vec![video("12")])));
    let two = json!({ "result": { "data": { "node": story("701", album("701", 1, vec![video("13")])) } } });
    let elsewhere = json!({ "units": [story("702", album("702", 1, vec![video("14")]))] });
    let page = |blocks: &[Value]| [("https://www.facebook.com/", html(blocks))];
    let want = PostRead::Album { videos: watches(&["12"]), items: 1, unseen: 0 };
    assert_eq!(read(url, &page(&[one.clone(), one.clone()])).await.0, want, "the same post twice");
    assert_eq!(read(url, &page(&[one.clone(), two])).await.0, PostRead::Unknown);
    let bare = json!({ "result": { "data": { "node": { "__typename": "Story", "post_id": "701" } } } });
    assert_eq!(read(url, &page(&[one, bare])).await.0, PostRead::Unknown, "a second post without attachments is one too");
    assert_eq!(read(url, &page(&[elsewhere])).await.0, PostRead::Unknown, "a post at another place of the page");
}

#[tokio::test]
async fn a_post_with_photos_only_is_an_album_without_videos() {
    let got = read_page(&[shown_node(story("700", album("700", 2, vec![photo("11"), photo("13")])))]).await;
    assert_eq!(got, PostRead::Album { videos: vec![], items: 2, unseen: 0 });
}

#[tokio::test]
async fn a_post_without_an_album_is_left_to_the_usual_way() {
    let single = json!([{ "media": { "__typename": "Video", "id": "12" }, "styles": { "attachment": {} } }]);
    assert_eq!(read_page(&[shown_node(story("700", single))]).await, PostRead::Other);
    assert_eq!(read_page(&[shown_node(story("700", json!([])))]).await, PostRead::Other, "a text");
}

#[tokio::test]
async fn a_shared_album_counts_only_when_the_post_has_no_media_itself() {
    let shared = story("900", album("900", 3, vec![photo("91"), video("92")]));
    let mut post = story("700", json!([]));
    post["attached_story"] = shared.clone();
    let set = "https://www.facebook.com/media/set/?set=pcb.900&type=3";
    let pages = [("https://www.facebook.com/groups/", html(&[shown_node(post)])), (set, media_page(&[photo("91"), video("92"), video("93")]))];
    let (got, asked) = read(GROUP_POST, &pages).await;
    assert_eq!(got, PostRead::Album { videos: watches(&["92", "93"]), items: 3, unseen: 0 });
    assert_eq!(asked[1], set, "the media set of the shared post");

    let mut own = story("700", json!([{ "media": { "__typename": "Video", "id": "12" } }]));
    own["attached_story"] = shared;
    assert_eq!(read_page(&[shown_node(own)]).await, PostRead::Other);
}

/// The media set is believed only when it holds what the post showed.
#[tokio::test]
async fn a_media_set_that_lacks_a_seen_item_is_not_used() {
    let kept = PostRead::Album { videos: watches(&["12"]), items: 8, unseen: 3 };
    let post = html(&[shown_node(story("700", album("700", 8, first_five())))]);
    let foreign: Vec<Value> = [photo("11"), video("12")].into_iter().chain((50..56).map(|i| video(&i.to_string()))).collect();
    for set in [Some(media_page(&foreign)), Some(html(&[])), None] {
        let mut pages = vec![("https://www.facebook.com/groups/", post.clone())];
        pages.extend(set.map(|s| (MEDIA_SET, s)));
        assert_eq!(read(GROUP_POST, &pages).await.0, kept);
    }
    // Nothing seen: nothing says that the set is this post's.
    let empty = html(&[shown_node(story("700", album("700", 8, vec![])))]);
    let pages = [("https://www.facebook.com/groups/", empty), (MEDIA_SET, media_page(&foreign))];
    assert_eq!(read(GROUP_POST, &pages).await.0, PostRead::Album { videos: vec![], items: 8, unseen: 8 });
}

#[tokio::test]
async fn an_item_that_does_not_say_what_it_is_is_unseen() {
    let nodes = vec![video("12"), json!({ "media": null }), json!(7), video("12&x=1"), media("Unavailable", "13"), json!({ "media": { "id": 14 } })];
    let got = read_page(&[shown_node(story("700", album("700", 6, nodes)))]).await;
    assert_eq!(got, PostRead::Album { videos: watches(&["12"]), items: 6, unseen: 5 });
}

#[tokio::test]
async fn odd_blocks_are_left_out_and_nesting_does_not_exhaust_the_stack() {
    let good = html(&[shown_node(story("700", album("700", 1, vec![video("12")])))]);
    let deep = |open: &str, close: &str| format!("{}1{}", open.repeat(100_000), close.repeat(100_000));
    let block = |text: &str| format!(r#"<script type="application/json">{text}</script>"#);
    let odd = [
        block(r#"{"post_id":"700","attachments":["#),
        block(""),
        block(&deep("[", "]")),
        block(&deep(r#"{"a":"#, "}")),
        block(r#"[null,3,"x",{"post_id":700,"attachments":{}},{"result":[1],"__typename":4},{"post_id":"700","attachments":[null,{"styles":9}]}]"#),
    ]
    .concat();
    for page in [format!("{odd}{good}"), format!("{good}{odd}<script type=\"application/json\">{{"), format!("{good}<script")] {
        let (got, _) = read(GROUP_POST, &[("https://", page)]).await;
        assert_eq!(got, PostRead::Album { videos: watches(&["12"]), items: 1, unseen: 0 });
    }
}

#[tokio::test]
async fn only_a_page_facebook_showed_is_read() {
    let good = html(&[shown_node(story("700", album("700", 1, vec![video("12")])))]);
    for (status, landed, read) in [
        (200, "https://www.facebook.com/groups/1/permalink/700/", true),
        (200, "https://facebook.com/groups/1/permalink/700/", true),
        (200, "https://www.facebook.com/login/?next=x", false),
        (200, "https://www.facebook.com/login.php?next=x", false),
        (200, "https://m.facebook.com/checkpoint/1/", false),
        (200, "https://facebook.com.seed.example/groups/1/permalink/700/", false),
        (200, "https://notfacebook.com/groups/1/permalink/700/", false),
        (400, "https://www.facebook.com/groups/1/permalink/700/", false),
    ] {
        let got = read_post_with(GROUP_POST, |_| std::future::ready(Some(answer(status, landed, good.clone())))).await;
        assert_eq!(got != PostRead::Unknown, read, "{status} {landed}");
    }
    let padding = " ".repeat(MAX_PAGE_BYTES);
    let got = read(GROUP_POST, &[("https://", format!("{good}{padding}"))]).await.0;
    assert_eq!(got, PostRead::Unknown, "a page over the limit");
}

#[test]
fn the_links_to_a_post() {
    let www = "https://www.facebook.com";
    for (url, id, asked) in [
        ("https://www.facebook.com/groups/12/permalink/700/", Some("700"), "/groups/12/permalink/700/"),
        ("http://facebook.com/groups/seed.group/posts/700?ref=share#x", Some("700"), "/groups/seed.group/posts/700/"),
        ("https://www.facebook.com/groups/12/posts/pfbid0AbC/", None, "/groups/12/posts/pfbid0AbC/"),
        ("https://www.facebook.com/groups/12/?multi_permalinks=700&notif_t=x", Some("700"), "/groups/12/permalink/700/"),
        ("https://www.facebook.com/seedpage/posts/mia-giorti/pfbid0AbC", None, "/seedpage/posts/mia-giorti/pfbid0AbC/"),
        ("https://web.facebook.com/seedpage/posts/700", Some("700"), "/seedpage/posts/700/"),
        ("https://M.Facebook.com/seedpage/posts/pfbid0AbC?mibextid=x", None, "/seedpage/posts/pfbid0AbC/"),
        ("https://www.facebook.com/seedpage/posts/mia-giorti/700/", Some("700"), "/seedpage/posts/mia-giorti/700/"),
        ("https://www.facebook.com/permalink.php?story_fbid=700&id=12&__tn__=x", Some("700"), "/permalink.php?story_fbid=700&id=12"),
        ("https://m.facebook.com/story.php?id=12&story_fbid=pfbid0AbC", None, "/story.php?story_fbid=pfbid0AbC&id=12"),
        ("https://www.facebook.com/share/p/1AbCdEf/?mibextid=x", None, "/share/p/1AbCdEf/"),
    ] {
        assert_eq!(post(url), Some(Post { id: id.map(str::to_string), url: format!("{www}{asked}") }), "{url}");
    }
    for url in [
        "https://www.facebook.com/watch/?v=700",
        "https://www.facebook.com/watch?v=700",
        "https://www.facebook.com/reel/700",
        "https://www.facebook.com/seedpage/videos/700/",
        "https://www.facebook.com/seedpage/videos/mia-giorti/700/",
        "https://www.facebook.com/share/v/1AbCdEf/",
        "https://www.facebook.com/share/r/1AbCdEf/",
        "https://www.facebook.com/share/1AbCdEf/",
        "https://www.facebook.com/video.php?v=700",
        "https://fb.watch/AbCdEf/",
        "https://www.facebook.com/photo/?fbid=700&set=pcb.1",
        "https://www.facebook.com/photo.php?fbid=700",
        "https://www.facebook.com/seedpage",
        "https://www.facebook.com/seedpage/posts/",
        "https://www.facebook.com/profile.php?id=12",
        "https://www.facebook.com/groups/12/",
        "https://www.facebook.com/groups/12/?multi_permalinks=700%2C701",
        "https://www.facebook.com/groups/12/permalink/",
        "https://www.facebook.com/groups/posts/700",
        "https://www.facebook.com/groups/12/permalink/seed/",
        "https://www.facebook.com/permalink.php?story_fbid=700",
        "https://www.facebook.com/permalink.php?story_fbid=a%26b&id=12",
        "https://www.facebook.com/",
        "https://facebook.com.seed.example/groups/12/permalink/700/",
        "https://notfacebook.com/groups/12/permalink/700/",
        "https://seed.example/https://www.facebook.com/groups/12/permalink/700/",
        "https://user:pw@www.facebook.com/groups/12/permalink/700/",
        "https://www.facebook.com:8443/groups/12/permalink/700/",
        "ftp://www.facebook.com/groups/12/permalink/700/",
        "not a link",
    ] {
        assert_eq!(post(url), None, "{url}");
    }
}

/// The job made for a video has the key a link to that video has.
#[test]
fn a_watch_address_is_already_its_own_key() {
    assert_eq!(omni_core::urlnorm::normalize(&watch("12")), watch("12"));
    assert_eq!(omni_core::urlnorm::normalize("https://m.facebook.com/seedpage/videos/12/"), watch("12"));
}

/// Without the `Sec-Fetch` headers Facebook answers 400; a cookie is never sent.
#[test]
fn the_page_is_asked_for_as_a_browser_opens_it() {
    let how = how();
    assert_eq!(how.user_agent, crate::browser::current_user_agent());
    assert_eq!(
        how.headers,
        [
            ("Accept", "text/html,application/xhtml+xml"),
            ("Accept-Language", "en-US,en;q=0.9"),
            ("Sec-Fetch-Mode", "navigate"),
            ("Sec-Fetch-Site", "none"),
            ("Sec-Fetch-Dest", "document"),
        ]
    );
}

#[test]
fn a_log_line_has_no_query() {
    assert_eq!(for_log("https://www.facebook.com/story.php?story_fbid=7&id=1"), "https://www.facebook.com/story.php");
}

/// The worker spawns it.
#[test]
fn the_reading_can_move_between_threads() {
    fn is_send<T: Send>(_: T) {}
    is_send(read_post(GROUP_POST));
}

/// Reads the post at the address in `OMNI_FB_POST` from the network.
#[tokio::test]
#[ignore = "needs the network and OMNI_FB_POST"]
async fn live_post() {
    let url = std::env::var("OMNI_FB_POST").expect("OMNI_FB_POST is the address of a public post");
    println!("{:?}", read_post(&url).await);
}

/// An album whose page names an item twice is not whole: the count says there is one more.
#[tokio::test]
async fn an_item_named_twice_is_one_item() {
    let got = read_page(&[shown_node(story("700", album("700", 3, vec![video("12"), photo("13"), video("12")])))]).await;
    assert_eq!(got, PostRead::Album { videos: watches(&["12"]), items: 3, unseen: 1 });
}

/// The page's general album holds the post's items too, and other stories' videos.
#[tokio::test]
async fn a_media_set_larger_than_the_album_or_in_two_versions_is_not_used() {
    let page = html(&[shown_node(story("700", album("700", 8, first_five())))]);
    let list = |more: &[&str]| media_page(&first_five().into_iter().chain(more.iter().map(|id| video(id))).collect::<Vec<_>>());
    let general = list(&["50", "51", "52", "53"]);
    let own = list(&["16", "17", "18"]);
    let kept = PostRead::Album { videos: watches(&["12"]), items: 8, unseen: 3 };
    let whole = PostRead::Album { videos: watches(&["12", "16", "17", "18"]), items: 8, unseen: 0 };
    for (set, want) in [
        (general.clone(), &kept),
        (format!("{general}{own}"), &whole),
        (format!("{own}{own}"), &whole),
        (format!("{own}{}", list(&["16", "17", "99"])), &kept),
    ] {
        let pages = [("https://www.facebook.com/groups/", page.clone()), (MEDIA_SET, set)];
        assert_eq!(&read(GROUP_POST, &pages).await.0, want);
    }
}

/// Media in another place than `media`, or an album without its items, is still the post's own.
#[tokio::test]
async fn a_shared_album_never_stands_in_for_media_of_the_post() {
    let sharing = |attachments: Value| {
        let mut post = story("700", attachments);
        post["attached_story"] = story("900", album("900", 1, vec![video("92")]));
        shown_node(post)
    };
    let styled = json!([{ "media": null, "styles": { "attachment": { "media": { "__typename": "Video", "id": "12" } } } }]);
    assert_eq!(read_page(&[sharing(styled.clone())]).await, PostRead::Other);
    assert_eq!(read_page(&[sharing(json!([])), sharing(styled)]).await, PostRead::Other, "one copy shows it, one does not");
    let hidden = PostRead::Album { videos: vec![], items: 4, unseen: 4 };
    for sub in [json!({ "count": 4 }), json!({ "count": 4, "nodes": null }), json!({ "count": 4, "nodes": [] })] {
        let own = json!([{ "styles": { "attachment": { "all_subattachments": sub } } }]);
        assert_eq!(read_page(&[sharing(own)]).await, hidden);
    }
}

/// A share code that leads to a feed with one story in it is not that story.
#[tokio::test]
async fn a_link_without_a_number_must_end_at_a_post() {
    let page = html(&[shown_node(story("700", album("700", 1, vec![video("12")])))]);
    let found = PostRead::Album { videos: watches(&["12"]), items: 1, unseen: 0 };
    for (landed, want) in [
        ("https://www.facebook.com/groups/seedgroup/", &PostRead::Unknown),
        ("https://www.facebook.com/seedpage", &PostRead::Unknown),
        ("https://www.facebook.com/", &PostRead::Unknown),
        ("https://www.facebook.com/groups/seedgroup/permalink/701/", &PostRead::Unknown),
        ("https://www.facebook.com/groups/seedgroup/permalink/700/?rdid=x", &found),
        ("https://www.facebook.com/seedpage/posts/pfbid0SeedSeed", &found),
        ("https://www.facebook.com/share/p/SeedCode1/", &found),
    ] {
        let get = |_: String| std::future::ready(Some(answer(200, landed, page.clone())));
        assert_eq!(&read_post_with("https://www.facebook.com/share/p/SeedCode1/", get).await, want, "{landed}");
    }
}

#[tokio::test]
async fn the_copies_of_a_post_complete_each_other() {
    let page = |copies: Vec<Value>| html(&copies.into_iter().map(|a| shown_node(story("700", a))).collect::<Vec<_>>());
    let uncounted = |nodes: Vec<Value>| json!([{ "styles": { "attachment": { "all_subattachments": { "nodes": nodes } } } }]);
    let two = || vec![video("12"), photo("13")];
    let three = [video("12"), photo("13"), video("14")];
    for (what, copies, set, videos, items, unseen) in [
        ("the larger size counts", vec![album("700", 2, two()), album("700", 4, vec![video("12")])], None, vec!["12"], 4, 2),
        ("a size in one copy is enough", vec![uncounted(two()), album("700", 2, vec![video("12")])], None, vec!["12"], 2, 0),
        ("each names another item", vec![album("700", 2, vec![video("12")]), album("700", 2, vec![video("14")])], None, vec!["12", "14"], 2, 0),
        ("no size, no media set", vec![uncounted(two())], None, vec!["12"], 3, 1),
        ("no size, the media set agrees", vec![uncounted(two())], Some(media_page(&two())), vec!["12"], 2, 0),
        ("no size, the media set has more", vec![uncounted(two())], Some(media_page(&three)), vec!["12"], 3, 1),
        ("more named than the size", vec![album("700", 1, two())], None, vec!["12"], 3, 1),
    ] {
        let mut pages = vec![("https://www.facebook.com/groups/", page(copies))];
        pages.extend(set.map(|s| (MEDIA_SET, s)));
        let want = PostRead::Album { videos: watches(&videos), items, unseen };
        assert_eq!(read(GROUP_POST, &pages).await.0, want, "{what}");
    }
}

#[tokio::test]
async fn media_beside_the_album_counts() {
    let beside = |other: Value| {
        let mut attachments = album("700", 2, vec![video("12"), photo("13")]);
        attachments.as_array_mut().unwrap().push(other);
        [shown_node(story("700", attachments))]
    };
    let of = |videos: &[&str], items, unseen| PostRead::Album { videos: watches(videos), items, unseen };
    assert_eq!(read_page(&beside(video("20"))).await, of(&["12", "20"], 3, 0));
    let styled = json!({ "styles": { "attachment": { "media": { "__typename": "Video", "id": "20" } } } });
    assert_eq!(read_page(&beside(styled)).await, of(&["12", "20"], 3, 0));
    assert_eq!(read_page(&beside(video("12"))).await, of(&["12"], 2, 0), "the same video again");
    assert_eq!(read_page(&beside(media("Seed", "20"))).await, of(&["12"], 3, 1));
    assert_eq!(read_page(&beside(json!({ "media": null }))).await, of(&["12"], 2, 0), "a link without media");
}

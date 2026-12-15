use chrono::{DateTime, NaiveDate};
use scraper::{Html, Selector};
use std::sync::LazyLock;

pub struct Post {
    pub id: i32,
    pub date: Option<NaiveDate>,
    pub views: u64,
    pub text: String,
    pub photo: Option<String>,
    pub forwarded: bool,
}

pub struct Page {
    pub posts: Vec<Post>,
    pub more: bool,
}

fn views(s: &str) -> u64 {
    let s = s.trim();
    let (value, scale) = if let Some(v) = s.strip_suffix('K') {
        (v, 1000.)
    } else if let Some(v) = s.strip_suffix('M') {
        (v, 1_000_000.)
    } else {
        (s, 1.)
    };
    (value.replace(',', ".").parse::<f64>().unwrap_or_default() * scale) as u64
}

// Keep undated, forwarded and media-only rows here: both readers need the raw cursor.
pub fn parse(html: &str, channel: &str) -> Page {
    static ROW: LazyLock<Selector> = LazyLock::new(|| Selector::parse("div[data-post]").unwrap());
    static MORE: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("a.tme_messages_more[data-before]").unwrap());
    static TIME: LazyLock<Selector> = LazyLock::new(|| Selector::parse("time[datetime]").unwrap());
    static TEXT: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse(".tgme_widget_message_text").unwrap());
    static VIEWS: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse(".tgme_widget_message_views").unwrap());
    static FORWARD: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse(".tgme_widget_message_forwarded_from").unwrap());
    static PHOTO: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse(".tgme_widget_message_photo_wrap[style]").unwrap());
    let doc = Html::parse_document(html);
    let posts = doc
        .select(&ROW)
        .filter_map(|row| {
            let (name, id) = row.attr("data-post")?.split_once('/')?;
            if !name.eq_ignore_ascii_case(channel) {
                return None;
            }
            let id: i32 = id.strip_suffix('g').unwrap_or(id).parse().ok()?;
            if id <= 0 {
                return None;
            }
            let date = row
                .select(&TIME)
                .filter_map(|n| n.attr("datetime"))
                .find_map(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.to_utc().date_naive());
            let forwarded = row.select(&FORWARD).next().is_some();
            let text = row
                .select(&TEXT)
                .next()
                .map(|n| n.text().collect::<Vec<_>>().join(" ").trim().to_owned())
                .unwrap_or_default();
            let views = row
                .select(&VIEWS)
                .next()
                .map(|n| views(&n.text().collect::<String>()))
                .unwrap_or_default();
            // One representative photo per post, not avatars or link-preview thumbnails.
            let photo = row.select(&PHOTO).find_map(|node| {
                let (_, rest) = node.attr("style")?.split_once("url(")?;
                let (url, _) = rest.split_once(')')?;
                let url = url.trim().trim_matches(['\'', '"']);
                crate::photos::cdn_url(url).map(|u| u.to_string())
            });
            Some(Post {
                id,
                date,
                views,
                text,
                photo,
                forwarded,
            })
        })
        .collect();
    Page {
        posts,
        more: doc.select(&MORE).next().is_some(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn channel_rows_keep_raw_cursor_and_real_photo_not_link_preview() {
        let html = r#"<div data-post="Other/12"></div>
        <div data-post="foo/8g"><a class="tgme_widget_message_photo_wrap" style="background-image:url('https://cdn1.telesco.pe/test')"></a></div>
        <div data-post="foo/bad"></div>
        <div data-post="foo/6"><a class="tgme_widget_message_link_preview" style="background-image:url('https://cdn1.telesco.pe/test')"></a></div>
        <div data-post="foo/5"><div class="tgme_widget_message_forwarded_from"></div></div>"#;
        let p = super::parse(html, "FOO");
        assert_eq!(p.posts.iter().map(|p| p.id).collect::<Vec<_>>(), [8, 6, 5]);
        assert_eq!(
            p.posts[0].photo.as_deref(),
            Some("https://cdn1.telesco.pe/test")
        );
        assert!(p.posts[1].photo.is_none());
        assert!(p.posts[2].forwarded);
    }
}

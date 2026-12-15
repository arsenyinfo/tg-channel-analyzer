use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{Client, Url};
use std::time::Duration;

// Long posts with illustrations are text-led. A majority of photos with
// short or absent captions indicates the images carry the story.
pub fn budget<'a>(posts: impl Iterator<Item = (&'a str, bool)>) -> usize {
    let (mut count, mut pictures, mut visual) = (0, 0, 0);
    for (text, has_photo) in posts {
        count += 1;
        if has_photo {
            pictures += 1;
            if text.trim().chars().take(121).count() <= 120 {
                visual += 1;
            }
        }
    }
    let limit = if visual * 2 >= count {
        12
    } else if visual * 4 >= count {
        6
    } else {
        3
    };
    pictures.min(limit)
}

const MAX_BYTES: usize = 4 * 1024 * 1024;
pub struct Photo {
    pub id: i32,
    pub jpeg: String,
}

pub fn cdn_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let prefix = host
        .strip_suffix(".telesco.pe")
        .or_else(|| host.strip_suffix(".telegram-cdn.org"))?;
    let digits = prefix.strip_prefix("cdn")?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && digits.bytes().all(|b| b.is_ascii_digit()))
    .then_some(url)
}

fn post_ref(raw: &str) -> Option<(&str, i32)> {
    let (name, id) = raw.strip_prefix("post:")?.split_once('/')?;
    crate::bot::normalize_channel(&format!("@{name}"))?;
    let id = id.parse().ok()?;
    (id > 0).then_some((name, id))
}
pub fn supported(raw: &str) -> bool {
    post_ref(raw).is_some() || cdn_url(raw).is_some()
}

async fn bytes(client: &Client, url: Url) -> Option<Vec<u8>> {
    let mut res = client.get(url).send().await.ok()?;
    if !res.status().is_success() || res.content_length().unwrap_or(0) > MAX_BYTES as u64 {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = res.chunk().await.ok()? {
        if buf.len() + chunk.len() > MAX_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
}

async fn fetch(client: Client, source: String) -> Option<String> {
    static DOWNLOAD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = DOWNLOAD.acquire().await.ok()?;
    let url = if let Some((name, id)) = post_ref(&source) {
        let page = bytes(
            &client,
            Url::parse(&format!("https://t.me/{name}/{id}?embed=1")).ok()?,
        )
        .await?;
        let posts = crate::telegram_posts::parse(std::str::from_utf8(&page).ok()?, name);
        let post = posts
            .posts
            .into_iter()
            .find(|p| p.id == id && !p.forwarded)?;
        cdn_url(&post.photo?)?
    } else {
        cdn_url(&source)?
    };
    // Cap concurrent decodes across all users on the Jetson, including timed-out jobs.
    static DECODE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let data = bytes(&client, url).await?;
    drop(permit);
    let permit = DECODE.acquire().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        thumbnail(&data)
    })
    .await
    .ok()?
}

fn thumbnail(data: &[u8]) -> Option<String> {
    let reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 12_000_000 {
        return None;
    }
    let img = image::load_from_memory(data).ok()?;
    let img = if w.max(h) > 768 {
        img.thumbnail(768, 768)
    } else {
        img
    };
    let mut out = vec![];
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82)
        .encode_image(&img.to_rgb8())
        .ok()?;
    Some(STANDARD.encode(out))
}

// Sample throughout the history, not just from the first album. Never pass URLs to the model.
pub async fn load(sources: Vec<(i32, String)>, limit: usize) -> Vec<Photo> {
    if limit == 0 || sources.is_empty() {
        return vec![];
    }
    let Ok(client) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return vec![];
    };
    let mut jobs = tokio::task::JoinSet::new();
    let mut out = vec![];
    let n = sources.len().min(limit);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    for i in 0..n {
        let (id, source) = sources[i * (sources.len() - 1) / (n - 1).max(1)].clone();
        let client = client.clone();
        jobs.spawn(async move { fetch(client, source).await.map(|jpeg| Photo { id, jpeg }) });
    }
    while let Ok(Some(job)) = tokio::time::timeout_at(deadline, jobs.join_next()).await {
        if let Ok(Some(photo)) = job {
            out.push(photo)
        }
    }
    out.sort_by_key(|p| p.id);
    log::info!("Prepared {} of {n} sampled photos", out.len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visual_density_controls_budget() {
        let long = "я".repeat(121);
        let sample =
            |short| budget((0..20).map(|i| (if i < short { "" } else { long.as_str() }, true)));
        assert_eq!(
            [sample(0), sample(5), sample(10), sample(20)],
            [3, 6, 12, 12]
        );
        assert_eq!(budget([("", true), ("caption", false)].into_iter()), 1);
        assert_eq!(budget([("text", false)].into_iter()), 0);
    }

    #[test]
    fn only_telegram_sources() {
        for value in [
            "https://cdn4.telesco.pe/a",
            "https://cdn1.telegram-cdn.org/b",
            "post:abcde/10",
        ] {
            assert!(supported(value));
        }
        for value in [
            "https://example.org/a",
            "http://cdn4.telesco.pe/a",
            "https://cdn4.telesco.pe.example.org/a",
            "post:abcde/0",
            "post:abcde/1?url=evil",
        ] {
            assert!(!supported(value));
        }
    }
    #[test]
    fn bounded_jpeg() {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(1024, 512)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let data = STANDARD
            .decode(thumbnail(bytes.get_ref()).unwrap())
            .unwrap();
        assert_eq!(
            image::guess_format(&data).unwrap(),
            image::ImageFormat::Jpeg
        );
        let img = image::load_from_memory(&data).unwrap();
        assert_eq!((img.width(), img.height()), (768, 384));
        assert!(thumbnail(b"not an image").is_none());
    }
    #[tokio::test]
    #[ignore = "public Telegram download only, no model"]
    async fn live_telegram_photo() {
        let name = std::env::var("TEST_PHOTO_POST").unwrap();
        let images = load(vec![(1, format!("post:{name}"))], 1).await;
        assert_eq!(images.len(), 1);
        let img = image::load_from_memory(&STANDARD.decode(&images[0].jpeg).unwrap()).unwrap();
        println!("JPEG {}x{}", img.width(), img.height());
    }
}

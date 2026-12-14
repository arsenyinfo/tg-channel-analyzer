use super::Result;
use fontdue::{
    layout::{CoordinateSystem, Layout, LayoutSettings, TextStyle},
    Font, FontSettings,
};
use image::{Rgb, RgbImage};
use std::io::Cursor;

fn draw(
    img: &mut RgbImage,
    font: &Font,
    text: &str,
    y: f32,
    size: f32,
    max_height: f32,
    color: [u8; 3],
) -> Result<()> {
    let mut layout = Layout::new(CoordinateSystem::PositiveYDown);
    let mut px = size;
    loop {
        layout.reset(&LayoutSettings {
            x: 72.,
            y,
            max_width: Some(936.),
            ..Default::default()
        });
        layout.append(&[font], &TextStyle::new(text, px, 0));
        if layout.height() <= max_height {
            break;
        }
        px -= 2.;
        if px < 22. {
            return Err("card text overflow".into());
        }
    }
    for g in layout.glyphs() {
        let (_, alpha) = font.rasterize_config(g.key);
        for (i, a) in alpha.into_iter().enumerate() {
            let x = g.x as u32 + (i % g.width) as u32;
            let y = g.y as u32 + (i / g.width) as u32;
            if let Some(bg) = img.get_pixel_mut_checked(x, y) {
                for (v, c) in bg.0.iter_mut().zip(color) {
                    *v = ((u16::from(*v) * (255 - a as u16) + u16::from(c) * a as u16) / 255) as u8;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn png(
    channel: &str,
    title: &str,
    text: &str,
    footer: &str,
    premium: bool,
) -> Result<Vec<u8>> {
    let path = std::env::var("WRAPPED_FONT").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf".into()
        } else {
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf".into()
        }
    });
    let font = Font::from_bytes(std::fs::read(path)?, FontSettings::default())?;
    let accent = if premium {
        [255, 164, 115]
    } else {
        [176, 249, 150]
    };
    let ink = [23, 23, 41];
    let mut img = RgbImage::from_pixel(1080, 1350, Rgb(ink));
    for (x, y, p) in img.enumerate_pixels_mut() {
        if y < 16
            || (1120..1126).contains(&y)
            || ((x as i32 - 955).pow(2) + (y as i32 - 110).pow(2) < 62 * 62)
        {
            *p = Rgb(accent)
        }
    }
    draw(&mut img, &font, "2026 / WRAPPED", 65., 60., 100., accent)?;
    draw(
        &mut img,
        &font,
        &format!("@{channel}"),
        175.,
        40.,
        70.,
        [255; 3],
    )?;
    draw(&mut img, &font, title, 300., 54., 160., accent)?;
    draw(&mut img, &font, text, 475., 64., 605., [255; 3])?;
    draw(&mut img, &font, footer, 1170., 35., 70., accent)?;
    draw(
        &mut img,
        &font,
        "@ScratchAuthorEgoBot",
        1250.,
        30.,
        70.,
        [255; 3],
    )?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a local Cyrillic font"]
    fn wrapped_png() {
        let bytes=png("partially_unsupervised","Год в одной фразе","Чтобы узнать, сколько готовить курицу в аэрогриле, ты поднимаешь локальную модель, Signal-бота на одноразовой симке и OpenAPPA. Корпорации не узнают твой рецепт. И санитары тоже.","Текстовых постов: 33",false).unwrap();
        let image = image::load_from_memory(&bytes).unwrap();
        assert_eq!((image.width(), image.height()), (1080, 1350));
        if let Ok(path) = std::env::var("WRAPPED_PREVIEW_PNG") {
            image.save(path).unwrap();
        }
    }
}

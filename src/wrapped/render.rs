use super::{receipt::Receipt, tr, Result};
use crate::localization::Lang;
use chrono::{Datelike, NaiveDate};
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
    [x, y, width]: [f32; 3],
    size: f32,
    max_height: f32,
    color: [u8; 3],
) -> Result<()> {
    let mut layout = Layout::new(CoordinateSystem::PositiveYDown);
    let mut px = size;
    loop {
        layout.reset(&LayoutSettings {
            x,
            y,
            max_width: Some(width),
            ..Default::default()
        });
        layout.append(&[font], &TextStyle::new(text, px, 0));
        if layout.height() <= max_height {
            break;
        }
        px -= 2.;
        if px < 18. {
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

fn font(mac: &str, linux: &str) -> Result<Font> {
    let path = if cfg!(target_os = "macos") {
        format!("/System/Library/Fonts/Supplemental/{mac}.ttf")
    } else {
        format!("/usr/share/fonts/truetype/{linux}.ttf")
    };
    let bytes = std::fs::read(path).or_else(|_| {
        std::fs::read(
            std::env::var("WRAPPED_FONT")
                .unwrap_or_else(|_| "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf".into()),
        )
    })?;
    Ok(Font::from_bytes(bytes, FontSettings::default())?)
}

fn stamp(date: Option<NaiveDate>, lang: Lang) -> String {
    let Some(date) = date else {
        return "2026".to_owned();
    };
    let months = match lang {
        Lang::Ru => [
            "ЯНВ", "ФЕВ", "МАР", "АПР", "МАЙ", "ИЮН", "ИЮЛ", "АВГ", "СЕН", "ОКТ", "НОЯ", "ДЕК",
        ],
        Lang::En => [
            "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
        ],
    };
    format!(
        "{:02} {} {}",
        date.day(),
        months[date.month0() as usize],
        date.year()
    )
}

pub(super) fn lines(receipt: &Receipt) -> [String; 3] {
    receipt.each_ref().map(|row| {
        let dots = ".".repeat(
            34usize
                .saturating_sub(row.label.chars().count() + row.value.chars().count())
                .max(2),
        );
        format!("{} {} {}", row.label, dots, row.value)
    })
}

pub(super) fn png(
    channel: &str,
    body: &str,
    receipt: &Receipt,
    date: Option<NaiveDate>,
    lang: Lang,
    premium: bool,
) -> Result<Vec<u8>> {
    let handle = format!("@{channel}");
    let serif = font("Georgia", "dejavu/DejaVuSerif")?;
    let display = font(
        "Georgia Bold Italic",
        "liberation2/LiberationSerif-BoldItalic",
    )?;
    let black = [32, 29, 25];
    let mono = font("Courier New Bold", "dejavu/DejaVuSansMono-Bold")?;
    let ink = if premium {
        [72, 50, 207]
    } else {
        [204, 53, 36]
    };
    let bg = if premium { [42, 36, 99] } else { [255, 92, 42] };
    let mut a = RgbImage::from_pixel(1080, 1350, Rgb(bg));
    let label = tr(lang, "ЧЕК КАНАЛА", "CHANNEL RECEIPT");

    let paper = [255, 249, 230];
    for (x, y, p) in a.enumerate_pixels_mut() {
        let zig = ((x as i32 % 32) - 16).unsigned_abs();
        if (92..1020).contains(&x) && y > 72 + zig && y < 1320 - zig {
            *p = Rgb([25, 21, 24])
        }
        if (76..1004).contains(&x) && y > 54 + zig && y < 1302 - zig {
            *p = Rgb(paper)
        }
    }
    let line = |img: &mut RgbImage, y: u32, h: u32, dash: bool| {
        for x in 126..954 {
            if !dash || x % 24 < 14 {
                for d in 0..h {
                    img.put_pixel(x, y + d, Rgb(black))
                }
            }
        }
    };
    draw(&mut a, &mono, label, [127., 106., 620.], 35., 48., black)?;
    draw(
        &mut a,
        &mono,
        &stamp(date, lang),
        [720., 106., 240.],
        35.,
        48.,
        black,
    )?;
    line(&mut a, 160, 3, false);
    draw(
        &mut a,
        &display,
        "Wrapped",
        [120., 152., 844.],
        172.,
        218.,
        ink,
    )?;
    line(&mut a, 376, 6, false);
    line(&mut a, 388, 2, false);
    draw(&mut a, &mono, &handle, [126., 418., 837.], 47., 66., black)?;
    draw(&mut a, &serif, body, [126., 510., 828.], 54., 331., black)?;
    line(&mut a, 869, 3, true);
    for (i, row) in lines(receipt).iter().enumerate() {
        draw(
            &mut a,
            &mono,
            row,
            [126., 889. + i as f32 * 49., 843.],
            38.,
            48.,
            if i == 2 { ink } else { black },
        )?;
    }
    // Decorative bars, not a payment code.
    let mut rng = channel.bytes().fold(73u32, |seed, b| {
        seed.wrapping_mul(31).wrapping_add(b.into())
    });
    for x in 0..207 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        if (rng >> 31) == 1 || x == 0 || x == 206 {
            for i in 0..4 {
                for y in 1068..1150 {
                    a.put_pixel(126 + x * 4 + i, y, Rgb(black));
                }
            }
        }
    }
    line(&mut a, 1179, 3, true);
    draw(
        &mut a,
        &mono,
        "@ScratchAuthorEgoBot",
        [305., 1203., 600.],
        39.,
        54.,
        black,
    )?;

    let mut out = Cursor::new(Vec::new());
    a.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires local fonts and a saved live_wrapped sample"]
    fn wrapped_png() -> Result<()> {
        let path = std::env::var("WRAPPED_SAMPLE")?;
        let r: crate::wrapped::generate::Report = serde_json::from_slice(&std::fs::read(&path)?)?;
        let lang = Lang::from_code(std::env::var("WRAPPED_TEST_LANG").ok().as_deref());
        let mut sheet = RgbImage::from_pixel(2780, 675, Rgb([251, 247, 239]));
        for (i, award) in r.awards.iter().enumerate() {
            let bytes = png(
                "partially_unsupervised",
                &award.body,
                award.receipt.as_ref().unwrap(),
                r.date,
                lang,
                i != 0,
            )?;
            let img = image::load_from_memory(&bytes)?.to_rgb8();
            assert_eq!(img.dimensions(), (1080, 1350));
            img.save(format!("{path}-{i}.png"))?;
            image::imageops::replace(
                &mut sheet,
                &image::imageops::resize(&img, 540, 675, image::imageops::FilterType::Lanczos3),
                560 * i as i64,
                0,
            );
        }
        sheet.save(format!("{path}.png"))?;
        Ok(())
    }
}

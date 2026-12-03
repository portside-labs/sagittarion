//! Database logos (`assets/logos`), rasterised once per size and drawn tinted, so they stay sharp at any
//! size and screen scale.

use std::collections::HashMap;
use std::sync::Arc;

use egui::{Color32, ColorImage, Context, Painter, Rect, TextureHandle, TextureOptions, pos2};
use parking_lot::Mutex;
use resvg::{tiny_skia, usvg};
use sag_core::DbKind;

fn svg(kind: DbKind) -> &'static [u8] {
    match kind {
        DbKind::Postgres => include_bytes!("../../assets/logos/postgres.svg"),
        DbKind::CockroachDb => include_bytes!("../../assets/logos/cockroachdb.svg"),
        DbKind::Sqlite => include_bytes!("../../assets/logos/sqlite.svg"),
        DbKind::MySql => include_bytes!("../../assets/logos/mysql.svg"),
        DbKind::MariaDb => include_bytes!("../../assets/logos/mariadb.svg"),
        DbKind::MongoDb => include_bytes!("../../assets/logos/mongodb.svg"),
        DbKind::Redis => include_bytes!("../../assets/logos/redis.svg"),
        DbKind::DuckDb => include_bytes!("../../assets/logos/duckdb.svg"),
        DbKind::ClickHouse => include_bytes!("../../assets/logos/clickhouse.svg"),
        DbKind::SqlServer => include_bytes!("../../assets/logos/sqlserver.svg"),
        DbKind::Turso => include_bytes!("../../assets/logos/turso.svg"),
        DbKind::Snowflake => include_bytes!("../../assets/logos/snowflake.svg"),
        DbKind::Odbc => include_bytes!("../../assets/logos/odbc.svg"),
    }
}

/// Textures by kind and size in physical pixels; `None` when the logo couldn't be drawn.
type Cache = Arc<Mutex<HashMap<(DbKind, u32), Option<TextureHandle>>>>;

/// Paints the logo of `kind` in `color`, centred in the square `rect`. False if it couldn't be drawn.
pub fn paint(painter: &Painter, rect: Rect, kind: DbKind, color: Color32) -> bool {
    let ctx = painter.ctx();
    let ppp = ctx.pixels_per_point();
    let px = (rect.width().min(rect.height()) * ppp).round().clamp(1.0, 1024.0) as u32;
    let Some(texture) = texture(ctx, kind, px) else { return false };
    // Whole physical pixels, so the bitmap maps 1:1 onto the screen.
    let side = px as f32 / ppp;
    let min = ((rect.center() - egui::Vec2::splat(side / 2.0)) * ppp).round() / ppp;
    let target = Rect::from_min_size(min, egui::Vec2::splat(side));
    painter.image(texture.id(), target, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), color);
    true
}

fn texture(ctx: &Context, kind: DbKind, px: u32) -> Option<TextureHandle> {
    let cache: Cache = ctx.data_mut(|d| d.get_temp_mut_or_default::<Cache>(egui::Id::unique("kind-logos")).clone());
    if let Some(t) = cache.lock().get(&(kind, px)) {
        return t.clone();
    }
    let texture = match rasterize(svg(kind), px) {
        Ok(image) => Some(ctx.load_texture(format!("logo-{kind:?}-{px}"), image, TextureOptions::LINEAR)),
        Err(e) => {
            tracing::warn!("logo for {kind:?}: {e}");
            None
        }
    };
    cache.lock().insert((kind, px), texture.clone());
    texture
}

/// Draws the SVG into a `px`×`px` white image whose alpha is the logo's coverage, ready to tint.
fn rasterize(data: &[u8], px: u32) -> Result<ColorImage, String> {
    let white: Vec<u8> = coverage(data, px)?.into_iter().flat_map(|a| [a; 4]).collect();
    Ok(ColorImage::from_rgba_premultiplied([px as usize, px as usize], &white))
}

/// How much of each pixel of a `px`×`px` square the logo covers (0–255), row by row.
fn coverage(data: &[u8], px: u32) -> Result<Vec<u8>, String> {
    let tree = usvg::Tree::from_data(data, &usvg::Options::default()).map_err(|e| e.to_string())?;
    let mut pixmap = tiny_skia::Pixmap::new(px, px).ok_or("empty image")?;
    let size = tree.size();
    let scale = px as f32 / size.width().max(size.height());
    let (dx, dy) = ((px as f32 - size.width() * scale) / 2.0, (px as f32 - size.height() * scale) / 2.0);
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale).post_translate(dx, dy), &mut pixmap.as_mut());
    Ok(pixmap.data().as_chunks::<4>().0.iter().map(|p| p[3]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_logo_draws() {
        for kind in DbKind::ALL {
            let alpha = coverage(svg(kind), 32).unwrap_or_else(|e| panic!("{kind:?}: {e}"));
            let covered = alpha.iter().filter(|&&a| a > 128).count();
            // Something visible, and not just a filled square.
            assert!(covered > 32 * 32 / 20 && covered < 32 * 32 * 9 / 10, "{kind:?} covers {covered} pixels");
        }
    }
}

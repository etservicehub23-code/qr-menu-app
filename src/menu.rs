use crate::auth::AppState;
use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Html;

struct MenuItem {
    name: String,
    description: Option<String>,
    price: String,
    photo_url: Option<String>,
}

struct MenuSection {
    category_name: String,
    items: Vec<MenuItem>,
}

#[derive(Template)]
#[template(path = "menu.html")]
struct MenuPage {
    restaurant_name: String,
    sections: Vec<MenuSection>,
    accent_color: Option<String>,
    logo_url: Option<String>,
}

pub async fn public_menu(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Html<String>, (StatusCode, &'static str)> {
    let restaurant: Option<(i64, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, name, accent_color, logo_url \
         FROM restaurants WHERE slug = $1 AND is_published = true",
    )
    .bind(&slug)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;

    let Some((restaurant_id, restaurant_name, accent_color, logo_url)) = restaurant else {
        return Err((StatusCode::NOT_FOUND, "menu not found"));
    };

    // Increment in-memory scan counter; background task flushes to DB every 30 s.
    {
        let mut buf = state.scan_buffer.lock().unwrap();
        let c = buf.entry(restaurant_id).or_insert(0);
        *c = c.saturating_add(1);
    }

    type MenuRow = (i64, String, String, Option<String>, i32, Option<String>);
    let rows: Vec<MenuRow> = sqlx::query_as(
        "SELECT mc.id, mc.name, mi.name, mi.description, mi.price_cents, mi.photo_url
         FROM menu_categories mc
         JOIN menu_items mi ON mi.category_id = mc.id AND mi.is_available = true
         WHERE mc.restaurant_id = $1
         ORDER BY mc.sort_order, mc.id, mi.sort_order, mi.id",
    )
    .bind(restaurant_id)
    .fetch_all(&state.pool)
    .await
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;

    let mut sections: Vec<MenuSection> = Vec::new();
    let mut current_cat: Option<i64> = None;

    for (cat_id, cat_name, item_name, item_desc, price_cents, photo_url) in rows {
        if current_cat != Some(cat_id) {
            sections.push(MenuSection {
                category_name: cat_name,
                items: Vec::new(),
            });
            current_cat = Some(cat_id);
        }
        if let Some(sec) = sections.last_mut() {
            sec.items.push(MenuItem {
                name: item_name,
                description: item_desc.filter(|d| !d.is_empty()),
                price: format!("{:.2}", price_cents as f64 / 100.0),
                photo_url: photo_url.filter(|u| !u.is_empty()),
            });
        }
    }

    // Filter empty strings from branding fields stored as NULL or ""
    let accent_color = accent_color.filter(|s| !s.is_empty());
    let logo_url = logo_url.filter(|s| !s.is_empty());

    let page = MenuPage {
        restaurant_name,
        sections,
        accent_color,
        logo_url,
    };

    let html = page
        .render()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "template render error"))?;

    Ok(Html(html))
}

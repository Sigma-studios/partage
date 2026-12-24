//! The admin's side of apps' buckets: a part of Settings, and what apps
//! deleted in the trash.

use crate::{
    App,
    drive_db::ROOT,
    drive_web::{bytes, enc, internal, settings_err, settings_ok},
    html::{admin_header, copy_link, esc, fmt_bytes, page, time},
    now,
    s3_db::AccessKey,
    sync::APP_TRASH_DAYS,
    web::Admin,
};
use axum::{
    Form, Router,
    extract::State,
    http::header,
    response::{Html, IntoResponse, Redirect, Response},
    routing::post,
};
use serde::Deserialize;
use std::sync::Arc;

type AppState = Arc<App>;

/// Where new buckets get their folders.
const FOLDER: &str = "Apps";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/s3/buckets", post(add_bucket))
        .route("/admin/s3/public", post(set_public))
        .route("/admin/s3/remove", post(remove_bucket))
        .route("/admin/s3/keys", post(add_key))
        .route("/admin/s3/keys/remove", post(remove_key))
        .route("/admin/s3/restore", post(restore))
}

#[derive(Deserialize)]
struct BucketForm {
    name: String,
    limit_amount: String,
    limit_unit: String,
}

async fn add_bucket(_: Admin, State(app): State<AppState>, Form(f): Form<BucketForm>) -> Response {
    let name = f.name.trim();
    if !s3s::path::check_bucket_name(name) {
        return settings_err(
            "A bucket's name has 3 to 63 lowercase letters, digits, dots and dashes.",
        );
    }
    let limit = match f.limit_amount.trim() {
        "" | "0" => None,
        a => match bytes(a, &f.limit_unit) {
            Some(l) => Some(l),
            None => return settings_err("That size is not valid (1 MB or more)."),
        },
    };
    let r = (|| {
        if app.db.bucket(name)?.is_some() {
            return Ok(false);
        }
        // A folder of that name may be left from an earlier bucket: its
        // files are the new one's.
        let node = app.db.ensure_dirs(ROOT, &[FOLDER, name], now())?;
        app.db.set_limit(&node, limit)?;
        app.db.add_bucket(name, &node, now())?;
        crate::drive::changed(&app);
        anyhow::Ok(true)
    })();
    match r {
        Ok(true) => settings_ok(&format!(
            "Bucket {name} created: now give it an access key."
        )),
        Ok(false) => settings_err("There is a bucket of that name already."),
        Err(e) => settings_err(&format!("Could not create the bucket: {e}")),
    }
}

#[derive(Deserialize)]
struct PublicForm {
    bucket: String,
    public: String,
}

async fn set_public(_: Admin, State(app): State<AppState>, Form(f): Form<PublicForm>) -> Response {
    let public = f.public == "1";
    match app.db.set_bucket_public(&f.bucket, public) {
        Ok(()) if public => settings_ok("Anyone with a file's address can now download it."),
        Ok(()) => settings_ok("Downloads now need a key or a signed link."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct NameForm {
    bucket: String,
}

async fn remove_bucket(_: Admin, State(app): State<AppState>, Form(f): Form<NameForm>) -> Response {
    let r = (|| {
        for m in app.db.multis(&f.bucket)? {
            // The sweeps delete the files of the parts.
            app.db.remove_multi(&m.id)?;
        }
        app.db.remove_bucket(&f.bucket)
    })();
    match r {
        Ok(()) => settings_ok("Bucket and keys removed. Its files are still in the Drive."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct KeyForm {
    bucket: String,
    label: String,
    read_only: Option<String>,
}

async fn add_key(_: Admin, State(app): State<AppState>, Form(f): Form<KeyForm>) -> Response {
    let label: String = f
        .label
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect();
    if label.is_empty() {
        return settings_err("Name the app that will use the key.");
    }
    match app.db.bucket(&f.bucket) {
        Ok(Some(_)) => {}
        Ok(None) => return settings_err("No such bucket."),
        Err(e) => return internal(e),
    }
    let key = AccessKey {
        id: format!("PK{}", crate::token(18).to_uppercase()),
        secret: crate::token(40),
        bucket: f.bucket,
        label,
        read_only: f.read_only.is_some(),
        created_at: now(),
        last_used: None,
    };
    if let Err(e) = app.db.add_access_key(&key) {
        return internal(e);
    }
    let url = app.cfg.s3_url.as_deref().unwrap_or("");
    (
        [(header::CACHE_CONTROL, "no-store")],
        Html(new_key(&key, url)),
    )
        .into_response()
}

#[derive(Deserialize)]
struct IdForm {
    id: String,
}

async fn remove_key(_: Admin, State(app): State<AppState>, Form(f): Form<IdForm>) -> Response {
    match app.db.remove_access_key(&f.id) {
        Ok(()) => settings_ok("Access key removed: it stopped working."),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct RestoreForm {
    bucket: String,
    hours: i64,
}

async fn restore(_: Admin, State(app): State<AppState>, Form(f): Form<RestoreForm>) -> Response {
    let r = (|| {
        let Some(b) = app.db.bucket(&f.bucket)? else {
            anyhow::bail!("no such bucket")
        };
        let since = now() - f.hours.clamp(1, 24 * 365) * 3600;
        let r = app.db.restore_app_deletes(&b.node, since)?;
        crate::drive::changed(&app);
        Ok(r)
    })();
    let (kind, text) = match r {
        Ok((back, 0)) => ("msg", format!("{back} files restored.")),
        Ok((back, left)) => (
            "msg",
            format!("{back} files restored; {left} left here, as newer files have their names."),
        ),
        Err(e) => ("err", format!("Could not restore: {e}")),
    };
    Redirect::to(&format!("/drive/trash?apps=1&{kind}={}", enc(&text))).into_response()
}

// Pages.

fn field(label: &str, value: &str) -> String {
    format!(
        "<h3>{label}</h3><div class=\"link\"><input readonly value=\"{}\" class=\"mono\">{}</div>",
        esc(value),
        copy_link(value)
    )
}

fn new_key(k: &AccessKey, url: &str) -> String {
    let mut b = admin_header("/settings");
    b += &format!(
        "<section><h2>Access key for {}</h2>\
         <p><strong>The secret key is shown only now</strong>: put it in the app's settings before leaving this page.</p>",
        esc(&k.label)
    );
    b += &field("Endpoint", url);
    b += &field("Bucket", &k.bucket);
    b += &field("Access key ID", &k.id);
    b += &field("Secret access key", &k.secret);
    b += &field("Region", "us-east-1");
    b += "<p class=\"muted\">Any region works. If the app offers it, choose <em>path-style</em> addresses.</p>\
          <p><a href=\"/settings#s3\">Back to Settings</a></p></section>";
    page("Access key", &b, &[])
}

pub fn settings_part(app: &App) -> anyhow::Result<String> {
    let mut b = String::from("<section id=\"s3\"><h2>Apps (S3)</h2>");
    let Some(url) = app.cfg.s3_url.as_deref() else {
        b += "<p class=\"muted\">Apps can store files in the Drive as they would on Amazon S3. To turn it on, set \
              <code>PARTAGE_PUBLIC_URL</code>: the address for apps is then the same with <code>s3.</code> in front, \
              or the one in <code>PARTAGE_S3_URL</code>.</p></section>";
        return Ok(b);
    };
    b += &format!(
        "<p class=\"muted\">Apps that speak S3 can store files in the Drive, at <code>{}</code>. Each bucket is a folder of the \
         Drive; what an app deletes or replaces there can be <a href=\"/drive/trash?apps=1\">taken back</a> for {APP_TRASH_DAYS} days. \
         That host name must lead to partage: on facade, add it to the app's domains.</p>",
        esc(url)
    );
    let keys = app.db.access_keys()?;
    for k in app.db.buckets()? {
        let folder = app.db.node(&k.node)?.filter(|n| n.trashed_at.is_none());
        let name = esc(&k.name);
        b += &format!("<h3>{name}</h3>");
        match &folder {
            Some(n) => {
                let used = fmt_bytes(app.db.tree_size(&n.id)?);
                b += &format!(
                    "<p>{} · <a href=\"/drive?f={id}\">Files</a> · <a href=\"/drive/item/{id}\">Size limit</a> · {}</p>",
                    match n.limit_bytes {
                        Some(l) => format!("{used} of {} used", fmt_bytes(l)),
                        None => format!("{used} used, no limit of its own"),
                    },
                    if k.public {
                        "<strong>public</strong>: anyone with a file's address can download it"
                    } else {
                        "private"
                    },
                    id = esc(&n.id),
                );
            }
            None => {
                b += "<p class=\"result error\">Its folder was deleted: apps get errors. Restore it from the trash, or remove the bucket.</p>"
            }
        }
        let mine: Vec<&AccessKey> = keys.iter().filter(|a| a.bucket == k.name).collect();
        if !mine.is_empty() {
            b += "<table><tr><th>App</th><th>Access key ID</th><th>Can</th><th>Last used</th><th></th></tr>";
            for a in mine {
                b += &format!(
                    "<tr><td class=\"name\">{}</td><td><code>{id}</code></td><td>{}</td><td>{}</td>\
                     <td class=\"actions-cell\"><form method=\"post\" action=\"/admin/s3/keys/remove\" class=\"inline\" \
                     onsubmit=\"return confirm('Remove this key? The app using it stops working.')\">\
                     <input type=\"hidden\" name=\"id\" value=\"{id}\"><button class=\"danger small\">Remove</button></form></td></tr>",
                    esc(&a.label),
                    if a.read_only {
                        "read"
                    } else {
                        "read and write"
                    },
                    a.last_used.map_or("never".into(), time),
                    id = esc(&a.id),
                );
            }
            b += "</table>";
        }
        b += &format!(
            "<form method=\"post\" action=\"/admin/s3/keys\" class=\"row\"><input type=\"hidden\" name=\"bucket\" value=\"{name}\">\
             <label style=\"flex:1\">New access key for<input name=\"label\" required maxlength=\"60\" placeholder=\"The app's name\"></label>\
             <label>Read only<span class=\"checkbox-field\"><input type=\"checkbox\" name=\"read_only\" value=\"1\"></span></label><button>Create key</button></form>\
             <div class=\"row\" style=\"margin-top:8px\">\
             <form method=\"post\" action=\"/admin/s3/public\" class=\"inline\"><input type=\"hidden\" name=\"bucket\" value=\"{name}\">\
             <input type=\"hidden\" name=\"public\" value=\"{}\"><button class=\"plain small\">{}</button></form>\
             <form method=\"post\" action=\"/admin/s3/remove\" class=\"inline\" \
             onsubmit=\"return confirm('Remove this bucket and its keys? Its files stay in the Drive.')\">\
             <input type=\"hidden\" name=\"bucket\" value=\"{name}\"><button class=\"danger small\">Remove bucket</button></form></div>",
            if k.public { "0" } else { "1" },
            if k.public {
                "Make private"
            } else {
                "Make downloads public"
            },
        );
    }
    b += &format!(
        "<h3>New bucket</h3><form method=\"post\" action=\"/admin/s3/buckets\" class=\"row\">\
         <label style=\"flex:1\">Name<input name=\"name\" required minlength=\"3\" maxlength=\"63\" \
         pattern=\"[a-z0-9][a-z0-9.\\-]+[a-z0-9]\" placeholder=\"my-app\"></label>\
         <label>Size limit<input type=\"number\" name=\"limit_amount\" min=\"0\" step=\"any\" placeholder=\"none\"></label>\
         <label>&nbsp;<select name=\"limit_unit\">{}</select></label><button>Create bucket</button></form></section>",
        crate::html::SIZE_UNITS
    );
    Ok(b)
}

/// Above what apps deleted, in the trash: takes it back by the bucket.
pub fn restore_form(app: &App) -> anyhow::Result<String> {
    let options: String = app
        .db
        .buckets()?
        .iter()
        .map(|b| format!("<option>{}</option>", esc(&b.name)))
        .collect();
    if options.is_empty() {
        return Ok(options);
    }
    Ok(format!(
        "<form method=\"post\" action=\"/admin/s3/restore\" class=\"row\">\
         <label>Restore everything deleted from<select name=\"bucket\">{options}</select></label>\
         <label>&nbsp;<select name=\"hours\"><option value=\"1\">in the last hour</option>\
         <option value=\"24\">in the last day</option>\
         <option value=\"{}\">in the last {APP_TRASH_DAYS} days</option></select></label>\
         <button class=\"plain\">Restore</button></form>",
        APP_TRASH_DAYS * 24 + 2,
    ))
}

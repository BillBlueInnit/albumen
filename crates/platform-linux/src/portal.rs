//! XDG desktop portals: system appearance and the native folder dialog (ADR 0015).
//!
//! Every call blocks on D-Bus, so callers keep them off the UI thread.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use futures_lite::StreamExt;
use zbus::{Connection, Fd, OwnedObjectPath, OwnedVariant, Proxy, Variant};

use crate::trash::percent_encode;

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const FILE_CHOOSER: &str = "org.freedesktop.portal.FileChooser";
const OPEN_URI: &str = "org.freedesktop.portal.OpenURI";
const REQUEST: &str = "org.freedesktop.portal.Request";
const APPEARANCE: &str = "org.freedesktop.appearance";

/// What the desktop reports. Keys it does not know keep their defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Appearance {
    pub is_dark: bool,
    pub high_contrast: bool,
    pub accent_rgba: Option<[u8; 4]>,
    pub reduced_motion: bool,
}

impl Appearance {
    fn apply(&mut self, key: &str, value: &Variant<'_>) {
        // `Read` in older portals wraps the value in a second variant.
        let value = match value {
            Variant::Variant(inner) => inner,
            other => other,
        };
        match key {
            "color-scheme" => self.is_dark = *value == Variant::U32(1),
            "contrast" => self.high_contrast = *value == Variant::U32(1),
            "reduced-motion" => self.reduced_motion = *value == Variant::U32(1),
            "accent-color" => self.accent_rgba = accent(value),
            _ => {}
        }
    }
}

/// Out-of-range components mean that the user has not chosen an accent color.
fn accent(value: &Variant<'_>) -> Option<[u8; 4]> {
    let Variant::Structure(rgb) = value else {
        return None;
    };
    let mut out = [255; 4];
    let [r, g, b] = rgb.fields() else {
        return None;
    };
    for (channel, value) in out.iter_mut().zip([r, g, b]) {
        let Variant::F64(v) = value else {
            return None;
        };
        if !(0.0..=1.0).contains(v) {
            return None;
        }
        *channel = (v * 255.0).round() as u8;
    }
    Some(out)
}

/// Reports the current appearance, then every change, until the session bus closes.
/// Returns an error when there is no portal, for example in a bare window manager.
pub fn watch_appearance(on_change: impl Fn(Appearance)) -> zbus::Result<()> {
    zbus::block_on(async {
        let connection = Connection::session().await?;
        let settings = Proxy::new(&connection, SERVICE, PATH, SETTINGS).await?;
        // Subscribe before reading, so a change in between is not lost.
        let mut changes = settings.receive_signal("SettingChanged").await?;
        let all: HashMap<String, HashMap<String, OwnedVariant>> =
            settings.call("ReadAll", &(vec![APPEARANCE],)).await?;
        let mut appearance = Appearance::default();
        for (key, value) in all.get(APPEARANCE).into_iter().flatten() {
            appearance.apply(key, value);
        }
        on_change(appearance);
        while let Some(change) = changes.next().await {
            let body = change.body();
            let Ok((namespace, key, value)) = body.deserialize::<(&str, &str, Variant<'_>)>()
            else {
                continue;
            };
            let before = appearance;
            if namespace == APPEARANCE {
                appearance.apply(key, &value);
            }
            if appearance != before {
                on_change(appearance);
            }
        }
        Ok(())
    })
}

/// Shows the desktop's folder dialog and waits for it. `None` means it was dismissed.
pub fn pick_folder(title: &str) -> zbus::Result<Option<PathBuf>> {
    zbus::block_on(async {
        let connection = Connection::session().await?;
        let chooser = Proxy::new(&connection, SERVICE, PATH, FILE_CHOOSER).await?;
        // The request path is predictable, which lets us subscribe before asking.
        let token = format!("albumen{}", std::process::id());
        let sender = connection
            .unique_name()
            .map(|name| name.trim_start_matches(':').replace('.', "_"))
            .unwrap_or_default();
        let expected = format!("{PATH}/request/{sender}/{token}");
        let request = Proxy::new(&connection, SERVICE, expected.as_str(), REQUEST).await?;
        let mut responses = request.receive_signal("Response").await?;
        let options = HashMap::from([
            ("handle_token", Variant::from(token.as_str())),
            ("directory", Variant::from(true)),
        ]);
        let _: OwnedObjectPath = chooser.call("OpenFile", &("", title, options)).await?;
        let Some(response) = responses.next().await else {
            return Ok(None);
        };
        let (status, results): (u32, HashMap<String, OwnedVariant>) =
            response.body().deserialize()?;
        if status != 0 {
            return Ok(None);
        }
        let uris = results
            .get("uris")
            .and_then(|value| Vec::<String>::try_from(value.try_clone().ok()?).ok())
            .unwrap_or_default();
        Ok(uris.first().and_then(|uri| path_from_uri(uri)))
    })
}

/// Selects a file in the file manager of the desktop.
pub fn show_in_folder(path: &Path) -> zbus::Result<()> {
    let uri = format!("file://{}", percent_encode(path.as_os_str().as_bytes()));
    zbus::block_on(async {
        let connection = Connection::session().await?;
        let manager = Proxy::new(
            &connection,
            "org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1",
        )
        .await?;
        manager.call("ShowItems", &(vec![uri], "")).await
    })
}

/// Lets the user choose an app to open a file with. The app may be Albumen itself, so
/// the default one is not simply started.
pub fn open_with_chooser(path: &Path) -> zbus::Result<()> {
    let file = File::open(path).map_err(|err| zbus::Error::Failure(err.to_string()))?;
    zbus::block_on(async {
        let connection = Connection::session().await?;
        let opener = Proxy::new(&connection, SERVICE, PATH, OPEN_URI).await?;
        let options = HashMap::from([("ask", Variant::from(true))]);
        let _: OwnedObjectPath = opener
            .call("OpenFile", &("", Fd::from(&file), options))
            .await?;
        Ok(())
    })
}

/// Opens a page in the browser of the user.
pub fn open_url(url: &str) -> zbus::Result<()> {
    zbus::block_on(async {
        let connection = Connection::session().await?;
        let opener = Proxy::new(&connection, SERVICE, PATH, OPEN_URI).await?;
        let options = HashMap::<&str, Variant>::new();
        let _: OwnedObjectPath = opener.call("OpenURI", &("", url, options)).await?;
        Ok(())
    })
}

fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let encoded = uri.strip_prefix("file://")?;
    let encoded = &encoded[encoded.find('/')?..];
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut rest = encoded.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
        bytes.push(u8::from_str_radix(hex, 16).ok()?);
        rest = &tail[2..];
    }
    (!bytes.contains(&0)).then(|| std::ffi::OsString::from_vec(bytes).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_portal_values() {
        let mut a = Appearance::default();
        a.apply("color-scheme", &Variant::Variant(Box::new(Variant::U32(1))));
        a.apply("contrast", &Variant::U32(0));
        a.apply("accent-color", &Variant::from((0.0_f64, 0.5_f64, 1.0_f64)));
        assert!(a.is_dark && !a.high_contrast);
        assert_eq!(a.accent_rgba, Some([0, 128, 255, 255]));
        a.apply(
            "accent-color",
            &Variant::from((-1.0_f64, -1.0_f64, -1.0_f64)),
        );
        a.apply("color-scheme", &Variant::U32(2));
        assert_eq!(a, Appearance::default());
    }

    #[test]
    fn decodes_file_uris() {
        let path = |uri| path_from_uri(uri).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(
            path("file:///home/a%20b/%E7%85%A7").as_deref(),
            Some("/home/a b/照")
        );
        assert_eq!(path("file://host/x").as_deref(), Some("/x"));
        for bad in [
            "https://x/y",
            "file://",
            "file:///a%2",
            "file:///a%zz",
            "file:///%00",
        ] {
            assert_eq!(path(bad), None, "{bad}");
        }
    }

    struct MockSettings;

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl MockSettings {
        fn read_all(
            &self,
            _namespaces: Vec<String>,
        ) -> HashMap<String, HashMap<String, Variant<'_>>> {
            let keys = HashMap::from([("color-scheme".to_owned(), Variant::U32(1))]);
            HashMap::from([(APPEARANCE.to_owned(), keys)])
        }
    }

    struct MockChooser;

    #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
    impl MockChooser {
        async fn open_file(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] connection: &Connection,
            _parent: &str,
            title: &str,
            options: HashMap<String, OwnedVariant>,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            assert_eq!(options["directory"], OwnedVariant::from(true));
            let token = String::try_from(options["handle_token"].try_clone()?)?;
            let sender = header
                .sender()
                .expect("sender")
                .trim_start_matches(':')
                .replace('.', "_");
            let path = format!("{PATH}/request/{sender}/{token}");
            let status = u32::from(title == "dismiss");
            let uris = Variant::from(vec!["file:///srv/My%20Photos"]);
            let results = HashMap::from([("uris", uris)]);
            connection
                .emit_signal(
                    header.sender().cloned(),
                    path.as_str(),
                    REQUEST,
                    "Response",
                    &(status, results),
                )
                .await?;
            Ok(OwnedObjectPath::try_from(path)?)
        }
    }

    /// Run with `dbus-run-session -- cargo test -p albumen-platform-linux -- --ignored portal`.
    #[test]
    #[ignore = "needs a private D-Bus session"]
    fn portal_round_trip() {
        use std::sync::mpsc;
        let (ready, on_ready) = mpsc::channel();
        std::thread::spawn(move || {
            zbus::block_on(async {
                let bus = zbus::connection::Builder::session()
                    .serve_at(PATH, MockSettings)
                    .serve_at(PATH, MockChooser)
                    .name(SERVICE)
                    .build()
                    .await
                    .expect("mock portal");
                ready.send(bus.clone()).expect("ready");
                std::future::pending::<()>().await;
            });
        });
        let bus = on_ready.recv().expect("portal is up");
        let (seen, on_seen) = mpsc::channel();
        std::thread::spawn(move || watch_appearance(|a| seen.send(a.is_dark).expect("seen")));
        assert!(on_seen.recv().expect("initial"), "starts dark");
        zbus::block_on(async {
            let light = (APPEARANCE, "color-scheme", Variant::U32(2));
            bus.emit_signal(None::<&str>, PATH, SETTINGS, "SettingChanged", &light)
                .await
        })
        .expect("signal");
        assert!(
            !on_seen.recv().expect("change"),
            "follows the switch to light"
        );

        let picked = pick_folder("choose").expect("dialog");
        assert_eq!(picked, Some(PathBuf::from("/srv/My Photos")));
        assert_eq!(pick_folder("dismiss").expect("dialog"), None);
    }
}

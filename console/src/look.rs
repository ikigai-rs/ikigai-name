//! How the console looks, as data: a folder a host gives with `--look`, over a plain one built in.
//!
//! ```text
//! look.json                 {"name": "…", "link": [{"label": "…", "href": "…"}]}
//! console.css               shape and type, after ikigai-ui's own
//! palette-light.css         fifteen `--token: #rrggbb;` lines; -dark and -high-contrast too
//! mark-light.svg, …         any other .svg, .png or .webp a stylesheet names
//! ```
//!
//! Every file is optional. A palette below the contrast floor stops the start, in words. The files
//! are read once, at the start, and only the ones found then are ever served.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ikigai_core::{
    ActionSpec, ArgSpec, Description, EndpointSpace, Error, Exact, FnEndpoint, Invocation,
    ReprType, Representation, UriTemplate, Verb,
};
use serde::Deserialize;

/// One look.
#[derive(Debug, Clone)]
pub struct Look {
    /// The name in the header.
    pub name: String,
    /// The header's other links.
    pub links: Vec<(String, String)>,
    files: BTreeMap<String, (&'static str, Vec<u8>)>,
    palettes: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    name: String,
    #[serde(default)]
    link: Vec<Link>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    label: String,
    href: String,
}

const PALETTES: [&str; 3] = ["light", "dark", "high-contrast"];
const MAX_FILE: u64 = 2 * 1024 * 1024;

fn media(file: &str) -> Option<&'static str> {
    match file.rsplit_once('.')?.1 {
        "css" => Some("text/css"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

impl Default for Look {
    fn default() -> Look {
        let files = [
            (
                "console.css",
                include_bytes!("../assets/look/console.css").as_slice(),
            ),
            (
                "empty.svg",
                include_bytes!("../assets/look/empty.svg").as_slice(),
            ),
        ];
        Look {
            name: "ikigai names".into(),
            links: Vec::new(),
            files: files
                .into_iter()
                .map(|(f, b)| (f.to_string(), (media(f).expect("a known type"), b.to_vec())))
                .collect(),
            palettes: BTreeMap::new(),
        }
    }
}

impl Look {
    /// The look in `dir`, over the built-in one.
    pub fn read(dir: &Path) -> Result<Look, String> {
        let mut look = Look::default();
        let wrong =
            |file: &str, e: &dyn std::fmt::Display| format!("{}: {e}", dir.join(file).display());
        for entry in std::fs::read_dir(dir).map_err(|e| wrong("", &e))? {
            let entry = entry.map_err(|e| wrong("", &e))?;
            let file = entry.file_name().to_string_lossy().into_owned();
            let kind = std::fs::metadata(entry.path()).map_err(|e| wrong(&file, &e))?;
            if !kind.is_file() || file.starts_with('.') {
                continue;
            }
            if kind.len() > MAX_FILE {
                return Err(wrong(&file, &"larger than 2 MB"));
            }
            let bytes = std::fs::read(entry.path()).map_err(|e| wrong(&file, &e))?;
            if file == "look.json" {
                let named: Named = serde_json::from_slice(&bytes).map_err(|e| wrong(&file, &e))?;
                look.name = named.name;
                look.links = Vec::new();
                for link in named.link {
                    if ikigai_fn::html::safe_href(&link.href).is_none() {
                        return Err(wrong(&file, &format!("{} is not a web address", link.href)));
                    }
                    look.links.push((link.label, link.href));
                }
            } else if let Some(name) = file
                .strip_prefix("palette-")
                .and_then(|f| f.strip_suffix(".css"))
                .filter(|n| PALETTES.contains(n))
            {
                let text = String::from_utf8(bytes).map_err(|e| wrong(&file, &e))?;
                let table =
                    ikigai_ui::palette::Table::parse(name, &text).map_err(|e| wrong(&file, &e))?;
                look.palettes.insert(name.to_string(), table.declarations());
            } else if let Some(media) = media(&file) {
                if file.starts_with("empty.") {
                    look.files.retain(|f, _| !f.starts_with("empty."));
                }
                look.files.insert(file, (media, bytes));
            }
        }
        Ok(look)
    }

    fn file(&self, name: &str) -> Option<&(&'static str, Vec<u8>)> {
        self.files.get(name).or_else(|| {
            // A picture named without its type, so a look may bring any.
            self.files
                .iter()
                .find(|(f, _)| f.rsplit_once('.').is_some_and(|(stem, _)| stem == name))
                .map(|(_, found)| found)
        })
    }
}

/// The look's files, and its palettes under ikigai-ui's own names. Bind it ahead of ikigai-ui.
pub fn space(look: Arc<Look>) -> EndpointSpace {
    let mut names = EndpointSpace::new();
    for (palette, declarations) in look.palettes.clone() {
        let id = format!("name-console-palette-{palette}");
        names = names.bind(
            Exact::new(format!("urn:iki:ui:palette:{palette}")),
            FnEndpoint::new(id.clone(), move |_: &Invocation<'_>| {
                Ok(
                    Representation::new(ReprType::new("text/plain"), declarations.clone())
                        .cacheable(),
                )
            })
            .with_description(
                Description::new(id)
                    .title("A palette")
                    .summary("The look's colors, one token a line.")
                    .verb(Verb::Meta)
                    .action(
                        ActionSpec::new(Verb::Source)
                            .summary("the colors")
                            .output("text/plain"),
                    ),
            ),
        );
    }
    let script = |_: &Invocation<'_>| {
        Ok(Representation::new(
            ReprType::new("text/javascript"),
            include_str!("../assets/console.js"),
        )
        .cacheable())
    };
    names
        .bind(
            Exact::new("urn:name:console:look:console.js"),
            FnEndpoint::new("name-console-script", script).with_description(
                Description::new("name-console-script")
                    .title("The console's script")
                    .summary("Marks the current page's link in the navigation.")
                    .verb(Verb::Meta)
                    .action(
                        ActionSpec::new(Verb::Source)
                            .summary("the script")
                            .output("text/javascript"),
                    ),
            ),
        )
        .bind(
            UriTemplate::parse("urn:name:console:look:{file}").expect("a template"),
            FnEndpoint::new("name-console-look", move |inv: &Invocation<'_>| {
                let name = inv.bindings.get("file").unwrap_or_default();
                let (media, bytes) = look
                    .file(name)
                    .ok_or_else(|| Error::NotFound(format!("no file {name} in this look")))?;
                Ok(Representation::new(ReprType::new(*media), bytes.clone()).cacheable())
            })
            .with_description(
                Description::new("name-console-look")
                    .title("A look's file")
                    .summary("A stylesheet or a picture of the look this console was started with.")
                    .verb(Verb::Meta)
                    .action(
                        ActionSpec::new(Verb::Source)
                            .summary("the file")
                            .input(
                                ArgSpec::new("file")
                                    .class("http://www.w3.org/2001/XMLSchema#string")
                                    .summary("its name")
                                    .binding()
                                    .example("console.css"),
                            )
                            .output("text/css")
                            .output("image/svg+xml")
                            .output("image/png")
                            .output("image/webp"),
                    ),
            ),
        )
}

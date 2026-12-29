//! Only direct root fields and App children carry authority. Ignore unrelated
//! display-mode extensions without letting them override a top-level field.
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;

use quick_xml::Reader;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use zeroize::Zeroizing;

use crate::HostError::{self, InvalidResponse, TooLarge};
use crate::{App, ServerInfo};

const ROOT_FIELDS: &[&str] = &[
    "hostname",
    "uniqueid",
    "appversion",
    "HttpsPort",
    "ServerCodecModeSupport",
    "currentgame",
    "PairStatus",
    "paired",
    "plaincert",
    "challengeresponse",
    "pairingsecret",
    "gamesession",
    "resume",
    "sessionUrl0",
];
const APP_FIELDS: &[&str] = &["ID", "AppTitle", "IsHdrSupported"];
const MAX_APPS: usize = 2048;

#[derive(Default)]
pub(crate) struct Fields(BTreeMap<String, Zeroizing<String>>);

impl Fields {
    pub fn required(&self, name: &str) -> Result<&str, HostError> {
        self.0
            .get(name)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or(InvalidResponse)
    }

    pub fn number<T: FromStr>(&self, name: &str) -> Result<T, HostError> {
        self.required(name)?.parse().map_err(|_| InvalidResponse)
    }

    fn flag(&self, name: &str) -> Result<bool, HostError> {
        match self.required(name)? {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => Err(InvalidResponse),
        }
    }

    fn label(&self, name: &str) -> Result<String, HostError> {
        let value = self.required(name)?;
        if value.len() > 1024 || value.chars().any(char::is_control) {
            return Err(InvalidResponse);
        }
        Ok(value.to_owned())
    }

    pub fn server_info(
        &self,
        http_port: u16,
        authenticated: bool,
    ) -> Result<ServerInfo, HostError> {
        let https_port = if self.0.contains_key("HttpsPort") {
            self.number("HttpsPort")?
        } else {
            http_port.checked_sub(5).ok_or(InvalidResponse)?
        };
        if https_port == 0 || https_port == http_port {
            return Err(InvalidResponse);
        }
        let paired = authenticated && self.flag("PairStatus")?;
        let unique_id = self.label("uniqueid")?;
        if !valid_id(&unique_id) {
            return Err(InvalidResponse);
        }
        Ok(ServerInfo {
            hostname: self.label("hostname")?,
            unique_id,
            app_version: self.label("appversion")?,
            https_port,
            paired,
            current_game: self.number("currentgame")?,
            codec_support: self.number("ServerCodecModeSupport")?,
        })
    }

    fn app(&self) -> Result<App, HostError> {
        let id = self.number("ID")?;
        if !(1..=i32::MAX as u32).contains(&id) {
            return Err(InvalidResponse);
        }
        Ok(App {
            id,
            title: self.label("AppTitle")?,
            hdr_supported: self.0.contains_key("IsHdrSupported") && self.flag("IsHdrSupported")?,
        })
    }
}

pub(crate) fn valid_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn check_status(tag: &BytesStart<'_>) -> Result<(), HostError> {
    let mut status = None;
    for (index, attr) in tag.attributes().enumerate() {
        if index >= 32 {
            return Err(TooLarge);
        }
        let attr = attr.map_err(|_| InvalidResponse)?;
        if attr.key.0 == "status_code" {
            status = Some(attr.value.parse::<i32>().map_err(|_| InvalidResponse)?);
        }
    }
    match status {
        Some(200) => Ok(()),
        Some(401 | 403) => Err(HostError::Unauthorized),
        Some(code) => Err(HostError::Status(code)),
        None => Err(InvalidResponse),
    }
}

#[derive(Default)]
pub(crate) struct Response {
    pub root: Fields,
    pub apps: Vec<App>,
}

impl Response {
    pub fn parse(body: &[u8]) -> Result<Self, HostError> {
        let mut reader = Reader::from_str(str::from_utf8(body).map_err(|_| InvalidResponse)?);
        reader.config_mut().expand_empty_elements = true;
        let mut output = Response::default();
        let mut app: Option<Fields> = None;
        let mut ids = HashSet::new();
        let mut depth = 0usize;
        let mut root_seen = false;
        let mut text: Option<Zeroizing<String>> = None;
        loop {
            match reader.read_event().map_err(|_| InvalidResponse)? {
                Event::Start(tag) => {
                    let name = tag.name().0;
                    if text.is_some() {
                        return Err(InvalidResponse);
                    }
                    match depth {
                        0 if !root_seen && name == "root" => {
                            check_status(&tag)?;
                            root_seen = true;
                        }
                        0 => return Err(InvalidResponse),
                        1 if name == "App" => {
                            if output.apps.len() >= MAX_APPS {
                                return Err(TooLarge);
                            }
                            app = Some(Fields::default());
                        }
                        1 if ROOT_FIELDS.contains(&name) => text = Some(Zeroizing::default()),
                        2 if app.is_some() && APP_FIELDS.contains(&name) => {
                            text = Some(Zeroizing::default())
                        }
                        12.. => return Err(TooLarge),
                        _ => {}
                    }
                    depth += 1;
                }
                Event::End(tag) => {
                    depth = depth.checked_sub(1).ok_or(InvalidResponse)?;
                    if let Some(value) = text.take() {
                        let fields = app.as_mut().unwrap_or(&mut output.root);
                        if fields.0.insert(tag.name().0.to_owned(), value).is_some() {
                            return Err(InvalidResponse);
                        }
                    } else if depth == 1 && tag.name().0 == "App" {
                        let entry = app.take().ok_or(InvalidResponse)?.app()?;
                        if !ids.insert(entry.id) {
                            return Err(InvalidResponse);
                        }
                        output.apps.push(entry);
                    }
                }
                Event::Text(value) => {
                    if let Some(buf) = &mut text {
                        buf.push_str(&value.xml10_content());
                    } else if depth == 0 && !value.trim().is_empty() {
                        return Err(InvalidResponse);
                    }
                }
                Event::CData(value) if depth > 0 => {
                    if let Some(buf) = &mut text {
                        buf.push_str(&value.xml10_content());
                    }
                }
                Event::GeneralRef(value) if depth > 0 => {
                    if let Some(buf) = &mut text {
                        if let Some(ch) = value.resolve_char_ref().map_err(|_| InvalidResponse)? {
                            buf.push(ch);
                        } else {
                            buf.push_str(resolve_xml_entity(&value).ok_or(InvalidResponse)?);
                        }
                    }
                }
                Event::Decl(_) if !root_seen => {}
                Event::Comment(_) => {}
                Event::Eof if root_seen && depth == 0 => return Ok(output),
                _ => return Err(InvalidResponse),
            }
        }
    }
}

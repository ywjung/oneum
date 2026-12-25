//! What a media server holds, asked for the UPnP way. The server's description says
//! where its ContentDirectory service takes commands (`describe`); a `Browse` command
//! sent there returns the children of a folder (`browse`) as a DIDL-Lite document
//! (`parse_didl`), each song with the addresses it can be fetched from
//! (`best_resource` picks the one to play).
//!
//! Servers differ in what they fill in and how well they keep to the documents'
//! grammar. Whatever is missing or unreadable is left out: an entry without a title
//! shows its id, a number that is none is `None`, an address that is not `http://` is
//! not offered.
use super::http::{self, Limits, Url};
use super::xml::{self, Event, Reader};
use super::{NetError, capped};

/// A device description is a few kilobytes.
const MAX_DESCRIPTION_BYTES: u64 = 1 << 20;
/// A page of 200 entries with every field filled in stays far below this.
const MAX_ANSWER_BYTES: u64 = 8 << 20;
/// The most entries asked for at once. Some servers answer slowly, or not at all,
/// when asked for a whole folder of thousands.
const MAX_PAGE: u32 = 200;
/// The most entries taken from one document (a server may send more than asked for).
const MAX_ENTRIES: usize = 1000;
/// The most entries in a row that are passed over because they cannot be read (see
/// [`browse_all`]). Each costs a question of its own, and a server of whose lists
/// nothing can be read is not asked for every entry of a long folder.
const MAX_UNREADABLE_IN_A_ROW: u32 = 32;
/// Titles, ids and the other texts of an entry are cut to this many characters.
const MAX_TEXT_CHARS: usize = 1024;
/// The most addresses kept per song: the file itself and a handful of conversions.
const MAX_RESOURCES: usize = 32;
/// What the type of every version of the ContentDirectory service begins with.
const CONTENT_DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:";

/// A media server and where to ask it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    /// Unique device name ("uuid:…").
    pub udn: String,
    pub location: String,
    /// Where ContentDirectory takes its commands (absolute).
    pub control_url: String,
}

/// Reads the description at `location` (what a search returns, see `ssdp`).
///
/// The ContentDirectory may belong to a device inside the described one (a router
/// with a media server in it); name and UDN are then that device's. A device that
/// states no name is called by its host, one without a UDN gets its location as one,
/// so that it can still be told from the others.
pub fn describe(location: &str) -> Result<Server, NetError> {
    describe_within(location, &Limits::new(MAX_DESCRIPTION_BYTES))
}

/// [`describe`] for a device that answered the search, which nobody has named: it
/// is on the local network and answers at once or is not worth waiting for, and the
/// address it gave is asked as it is (not one it sends on to).
pub fn describe_found(location: &str) -> Result<Server, NetError> {
    let limits = Limits {
        connect: std::time::Duration::from_secs(2),
        read: std::time::Duration::from_secs(3),
        redirects: 0,
        ..Limits::new(MAX_DESCRIPTION_BYTES)
    };
    describe_within(location, &limits)
}

fn describe_within(location: &str, limits: &Limits) -> Result<Server, NetError> {
    let base = Url::parse(location)?;
    let bytes = http::get(location, limits)?;
    parse_description(&String::from_utf8_lossy(&bytes), location, &base)
}

#[derive(Default)]
struct Device {
    name: Option<String>,
    udn: Option<String>,
    /// The `controlURL` of its ContentDirectory service, as written.
    control: Option<String>,
}

fn parse_description(text: &str, location: &str, base: &Url) -> Result<Server, NetError> {
    let mut reader = Reader::new(text);
    // The open elements' names, without prefix and in lower case.
    let mut path: Vec<String> = Vec::new();
    // The open `<device>` elements, outermost first.
    let mut devices: Vec<Device> = Vec::new();
    // Type and control address of the `<service>` being read.
    let mut service: Option<(String, String)> = None;
    let mut url_base: Option<String> = None;
    let mut outermost: Option<Device> = None;
    let mut chosen: Option<Device> = None;
    while let Some(event) = reader.next_event() {
        match event.map_err(|_| NetError::BadResponse("the description is not XML"))? {
            Event::Start { name, .. } => {
                let name = xml::local(&name).to_ascii_lowercase();
                match name.as_str() {
                    "device" => devices.push(Device::default()),
                    "service" => service = Some(Default::default()),
                    _ => {}
                }
                path.push(name);
            }
            Event::Text(text) => {
                let [.., parent, element] = path.as_slice() else {
                    continue;
                };
                let text = text.trim();
                let short = || capped(text, MAX_TEXT_CHARS).to_string();
                match (parent.as_str(), element.as_str()) {
                    ("device", "friendlyname") => {
                        if let Some(device) = devices.last_mut() {
                            device.name.get_or_insert_with(short);
                        }
                    }
                    ("device", "udn") => {
                        if let Some(device) = devices.last_mut() {
                            device.udn.get_or_insert_with(short);
                        }
                    }
                    ("service", "servicetype") => {
                        if let Some((kind, _)) = &mut service {
                            *kind = text.to_string();
                        }
                    }
                    ("service", "controlurl") => {
                        if let Some((_, control)) = &mut service {
                            *control = text.to_string();
                        }
                    }
                    (_, "urlbase") => {
                        url_base.get_or_insert_with(|| text.to_string());
                    }
                    _ => {}
                }
            }
            Event::End { .. } => match path.pop().as_deref() {
                Some("service") => {
                    if let Some((kind, control)) = service.take()
                        && kind.starts_with(CONTENT_DIRECTORY)
                        && !control.is_empty()
                        && let Some(device) = devices.last_mut()
                    {
                        device.control.get_or_insert(control);
                    }
                }
                Some("device") => {
                    if let Some(device) = devices.pop() {
                        if device.control.is_some() && chosen.is_none() {
                            chosen = Some(device);
                        } else if devices.is_empty() && outermost.is_none() {
                            outermost = Some(device);
                        }
                    }
                }
                _ => {}
            },
        }
    }
    let device = chosen.ok_or(NetError::BadResponse(
        "the device has no ContentDirectory service",
    ))?;
    let outermost = outermost.unwrap_or_default();
    // Addresses in a description are relative to `URLBase` when there is one (UPnP
    // 1.0), else to the description itself.
    let description = base;
    let base = url_base
        .and_then(|url_base| Url::parse(&url_base).ok())
        .filter(|url_base| may_lead_to(url_base, description))
        .unwrap_or_else(|| description.clone());
    let control_url = base
        .join(device.control.as_deref().unwrap_or_default())
        .ok()
        .filter(|control| may_lead_to(control, description))
        .ok_or(NetError::BadResponse(
            "the ContentDirectory's address cannot be used",
        ))?
        .to_string();
    Ok(Server {
        name: device
            .name
            .or(outermost.name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| base.host.clone()),
        udn: device
            .udn
            .or(outermost.udn)
            .filter(|udn| !udn.is_empty())
            .unwrap_or_else(|| location.to_string()),
        location: location.to_string(),
        control_url,
    })
}

/// One page of a folder's children.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub entries: Vec<Entry>,
    /// How many the folder holds in all (0 when the server does not say).
    pub total: u32,
    /// How many of the folder's entries the page stands for, from where it was asked
    /// for: those in `entries`, those that were left out of them (an entry without
    /// an id), and the one that could not be read (`unread`). The page after this
    /// one begins that many further on. It is counted from the list as it was read,
    /// never taken from the server's word (NumberReturned): a server that says more
    /// than it wrote would have the entries between skipped.
    pub returned: u32,
    /// The entry the page was asked from cannot be read: the list stops being XML
    /// in it. The page then stands for that entry alone and holds nothing, so that
    /// the one after it begins behind the entry; whoever shows the folder says that
    /// something of it is missing.
    pub unread: bool,
}

/// What follows a page of a folder that is read page by page (see [`browse_all`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rest {
    /// The next page, which is asked for now.
    Follows,
    /// Nothing: the folder was read to its end, or the reading failed with this
    /// page.
    Nothing,
    /// More, which is not read: the reading went as far into the folder as it goes.
    NotRead {
        /// How many of the folder's entries were read.
        read: u32,
        /// How many the folder holds, where its server says so (and says more than
        /// were read).
        of: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Folder(Folder),
    Item(Item),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Folder {
    pub id: String,
    pub title: String,
    pub child_count: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: String,
    pub title: String,
    /// Who performs the song. `None` also when only the album's artist is known.
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub track_number: Option<u32>,
    pub art_url: Option<String>,
    /// False for pictures, videos and the like.
    pub audio: bool,
    pub resources: Vec<Resource>,
}

/// One address an item can be fetched from, and what is found there.
#[derive(Debug, Clone, PartialEq)]
pub struct Resource {
    pub url: String,
    /// The third field of protocolInfo, lower case ("audio/flac").
    pub mime: String,
    pub size: Option<u64>,
    pub duration_ms: Option<u64>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    /// The server makes this from the file on request (`DLNA.ORG_CI=1` in the fourth
    /// field of protocolInfo): another format, another bitrate. Not the file itself.
    pub converted: bool,
}

/// The children of folder `id` ("0" is the root), `count` of them from `start`.
///
/// At most 200 are asked for at once, and never 0 (which a server reads as "all of
/// them"): a folder is read page by page (see [`browse_all`]).
///
/// The page holds what could be read of the server's list and says how many of the
/// folder's entries that was (`Page::returned`): fewer than the server sent where
/// its list stops being XML on the way. Where it does so in the very entry at
/// `start`, the page holds nothing and stands for that entry (`Page::unread`).
pub fn browse(server: &Server, id: &str, start: u32, count: u32) -> Result<Page, NetError> {
    let base = Url::parse(&server.control_url)?;
    let count = count.clamp(1, MAX_PAGE);
    let command = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:Browse xmlns:u=\"urn:schemas-upnp-org:service:ContentDirectory:1\">\
         <ObjectID>{}</ObjectID>\
         <BrowseFlag>BrowseDirectChildren</BrowseFlag>\
         <Filter>*</Filter>\
         <StartingIndex>{start}</StartingIndex>\
         <RequestedCount>{count}</RequestedCount>\
         <SortCriteria></SortCriteria>\
         </u:Browse>\
         </s:Body>\
         </s:Envelope>",
        xml::escape(id)
    );
    let headers = [
        ("Content-Type", "text/xml; charset=\"utf-8\""),
        (
            "SOAPACTION",
            "\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\"",
        ),
    ];
    let (status, bytes) = http::post(
        &server.control_url,
        &headers,
        command.as_bytes(),
        &Limits::new(MAX_ANSWER_BYTES),
    )?;
    let answer = parse_answer(&String::from_utf8_lossy(&bytes));
    if let Some(error) = answer.error {
        return Err(NetError::Upnp(error));
    }
    if !(200..300).contains(&status) {
        return Err(NetError::Status(status));
    }
    let didl = answer
        .result
        .ok_or(NetError::BadResponse("the answer holds no Result"))?;
    let list = read_didl(&didl, &base);
    // The page stands for what was read of the list, whatever it ended with: what
    // was not read of it is asked for again, from there (the entry a server cut its
    // list off in comes whole with the next page).
    let unread = list.read == 0
        && match list.ended {
            // The very entry that was asked from cannot be read. It is passed
            // over, alone: the entries behind it may be read well.
            Ended::Broken { in_an_entry: true } => true,
            // The list cannot be read from its start, and the server says that it
            // sent entries: the first of them is one that cannot be read (its tag
            // is not XML). Without that word the list is taken for an empty one
            // that is not closed as it should be.
            Ended::Broken { in_an_entry: false } => answer.returned.is_some_and(|said| said > 0),
            // (A list that holds nothing is the folder's end, whatever number
            // comes with it.)
            Ended::Whole | Ended::Full => false,
        };
    Ok(Page {
        entries: list.entries,
        total: answer.total.unwrap_or(0),
        returned: if unread { 1 } else { list.read },
        unread,
    })
}

/// Reads folder `id` from its start, page by page, and hands each page to `take`
/// with what follows it ([`Rest`]); `take` says whether to go on (the listener may
/// have gone elsewhere). A page that could not be asked for is handed over as its
/// error, and is the last: a folder that was not read whole is not taken for one
/// that was.
///
/// The page after one begins where that one ended on the server (`Page::returned`),
/// not as many entries further as were kept of it: one that was left out would be
/// asked for again, and with it the entry after it a second time. The folder is read
/// until its server sends nothing more, or has sent as many entries as it says there
/// are; a server that sends fewer at once than it was asked for, or does not say how
/// many there are, is so read to the end too.
///
/// An entry that cannot be read is passed over (`Page::unread`) and the reading
/// goes on behind it: one such entry does not cost the folder the rest. More than
/// [`MAX_UNREADABLE_IN_A_ROW`] of them one after the other end the reading with an
/// error.
///
/// Every page but the last stands for one entry at least, and no page is asked for
/// further than `most` entries into the folder: that ends the reading whatever the
/// server sends, and where it does, the last page says that more was not read
/// ([`Rest::NotRead`]).
pub fn browse_all(
    server: &Server,
    id: &str,
    most: usize,
    mut take: impl FnMut(Result<Page, NetError>, Rest) -> bool,
) {
    // (Places in a folder are counted in 32 bits; a count that has run to its end
    // is not one to ask on from.)
    let most = u32::try_from(most).unwrap_or(u32::MAX);
    let mut start = 0u32;
    let mut unreadable = 0u32;
    loop {
        let mut result = browse(server, id, start, MAX_PAGE);
        if let Ok(page) = &result {
            unreadable = if page.unread { unreadable + 1 } else { 0 };
            if unreadable >= MAX_UNREADABLE_IN_A_ROW {
                result = Err(NetError::BadResponse("the list of a folder cannot be read"));
            }
        }
        let rest = match &result {
            Ok(page) => {
                start = start.saturating_add(page.returned);
                if page.returned == 0 || (page.total != 0 && start == page.total) {
                    Rest::Nothing
                } else if start < most {
                    // (A server that has sent more than it says there are is not
                    // gone by: it is asked until it sends nothing.)
                    Rest::Follows
                } else {
                    Rest::NotRead {
                        read: start,
                        of: Some(page.total).filter(|total| *total > start),
                    }
                }
            }
            Err(_) => Rest::Nothing,
        };
        if !take(result, rest) || rest != Rest::Follows {
            return;
        }
    }
}

#[derive(Default)]
struct Answer {
    /// The DIDL-Lite document, unescaped.
    result: Option<String>,
    total: Option<u32>,
    /// How many entries the server says it sent.
    returned: Option<u32>,
    /// What the server says went wrong, when the answer is a SOAP fault.
    error: Option<String>,
}

/// Takes what is needed from the answer to a `Browse`. What cannot be read is left
/// out; the caller says what is missing.
fn parse_answer(text: &str) -> Answer {
    let mut answer = Answer::default();
    let mut reader = Reader::new(text);
    let mut path: Vec<String> = Vec::new();
    let mut fault = false;
    let (mut code, mut description, mut fault_string) = (None, None, None);
    while let Some(Ok(event)) = reader.next_event() {
        match event {
            Event::Start { name, .. } => {
                let name = xml::local(&name).to_ascii_lowercase();
                match name.as_str() {
                    "fault" => fault = true,
                    // An empty folder may come as an empty Result.
                    "result" => answer.result = answer.result.or(Some(String::new())),
                    _ => {}
                }
                path.push(name);
            }
            Event::Text(text) => {
                let text = text.trim();
                let short = || capped(text, MAX_TEXT_CHARS).to_string();
                match path.last().map(String::as_str) {
                    Some("result") => {
                        if let Some(result) = &mut answer.result
                            && result.is_empty()
                        {
                            result.push_str(text);
                        }
                    }
                    Some("totalmatches") => answer.total = answer.total.or(text.parse().ok()),
                    Some("numberreturned") => {
                        answer.returned = answer.returned.or(text.parse().ok());
                    }
                    Some("errorcode") => {
                        code.get_or_insert_with(short);
                    }
                    Some("errordescription") => {
                        description.get_or_insert_with(short);
                    }
                    Some("faultstring") => {
                        fault_string.get_or_insert_with(short);
                    }
                    _ => {}
                }
            }
            Event::End { .. } => {
                path.pop();
            }
        }
    }
    if fault || code.is_some() {
        answer.error = [description, code, fault_string]
            .into_iter()
            .flatten()
            .find(|text| !text.is_empty())
            .or_else(|| Some("the command failed".to_string()));
    }
    answer
}

/// Reads a DIDL-Lite document; addresses in it are resolved against `base`.
///
/// Entries without an id are left out (a folder without one cannot be opened), as is
/// everything after the 1000th entry and after the place where the document stops
/// being XML.
pub fn parse_didl(didl: &str, base: &Url) -> Vec<Entry> {
    read_didl(didl, base).entries
}

/// What was taken from a DIDL-Lite document.
struct Didl {
    entries: Vec<Entry>,
    /// How many entries of the document were read to their end: those kept, and
    /// those left out for having no id.
    read: u32,
    ended: Ended,
}

/// Where the reading of a DIDL-Lite document ended.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Ended {
    /// At the document's end: all its entries were read.
    Whole,
    /// With as many entries kept as are taken from one document: it may hold more.
    Full,
    /// Where the document stopped being XML: what came after that place was not
    /// read. Inside an entry, that entry is among what was not read; between two
    /// entries it may be the list that is not closed as it should be (all its
    /// entries were read), or the tag of the next entry that cannot be read.
    Broken { in_an_entry: bool },
}

fn read_didl(didl: &str, base: &Url) -> Didl {
    let mut reader = Reader::new(didl);
    let mut entries = Vec::new();
    let mut read = 0u32;
    let mut draft: Option<Draft> = None;
    // How far inside the entry being read the reader is: 1 in one of its fields.
    let mut depth = 0usize;
    let mut field: Option<Field> = None;
    let ended = loop {
        if entries.len() >= MAX_ENTRIES {
            break Ended::Full;
        }
        let event = match reader.next_event() {
            Some(Ok(event)) => event,
            Some(Err(_)) => {
                break Ended::Broken {
                    in_an_entry: draft.is_some(),
                };
            }
            None => break Ended::Whole,
        };
        match event {
            Event::Start { name, attrs } => {
                if draft.is_none() {
                    let folder = match xml::local(&name) {
                        "container" => true,
                        "item" => false,
                        _ => continue,
                    };
                    draft = Some(Draft::new(folder, &attrs));
                    depth = 0;
                } else {
                    depth += 1;
                    if depth == 1 {
                        field = Some(Field {
                            name: xml::local(&name).to_ascii_lowercase(),
                            attrs,
                            text: String::new(),
                        });
                    }
                }
            }
            Event::Text(text) => {
                if depth == 1
                    && let Some(field) = &mut field
                {
                    field.text.push_str(&text);
                }
            }
            Event::End { .. } => {
                if depth > 0 {
                    if depth == 1
                        && let (Some(draft), Some(field)) = (&mut draft, field.take())
                    {
                        draft.take(&field, base);
                    }
                    depth -= 1;
                } else if let Some(draft) = draft.take() {
                    read += 1;
                    entries.extend(draft.finish());
                }
            }
        }
    };
    Didl {
        entries,
        read,
        ended,
    }
}

/// One element inside an entry (`<dc:title>`, `<res …>`).
struct Field {
    /// Without prefix, in lower case.
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
}

/// An entry while it is being read.
#[derive(Default)]
struct Draft {
    folder: bool,
    id: String,
    child_count: Option<u32>,
    title: Option<String>,
    creator: Option<String>,
    /// From an `<upnp:artist>` without a role…
    artist: Option<String>,
    /// …with a role other than AlbumArtist ("Performer", "Composer")…
    artist_in_role: Option<String>,
    /// …and with the role AlbumArtist.
    album_artist: Option<String>,
    album: Option<String>,
    genre: Option<String>,
    track_number: Option<u32>,
    art_url: Option<String>,
    class: Option<String>,
    resources: Vec<Resource>,
}

impl Draft {
    fn new(folder: bool, attrs: &[(String, String)]) -> Draft {
        Draft {
            folder,
            id: capped(attr(attrs, "id").unwrap_or_default(), MAX_TEXT_CHARS).to_string(),
            child_count: attr(attrs, "childCount").and_then(|count| count.trim().parse().ok()),
            ..Draft::default()
        }
    }

    fn take(&mut self, field: &Field, base: &Url) {
        let text = field.text.trim();
        match field.name.as_str() {
            "title" => keep(&mut self.title, text),
            "creator" => keep(&mut self.creator, text),
            "artist" => {
                let slot = match attr(&field.attrs, "role") {
                    None => &mut self.artist,
                    Some(role) if role.trim().eq_ignore_ascii_case("AlbumArtist") => {
                        &mut self.album_artist
                    }
                    Some(_) => &mut self.artist_in_role,
                };
                keep(slot, text);
            }
            "album" => keep(&mut self.album, text),
            "genre" => keep(&mut self.genre, text),
            "class" => keep(&mut self.class, text),
            "originaltracknumber" => {
                self.track_number = self.track_number.or(text.parse().ok());
            }
            "albumarturi" => {
                if self.art_url.is_none() {
                    self.art_url = http_url(base, text);
                }
            }
            "res" => {
                if self.resources.len() < MAX_RESOURCES
                    && let Some(resource) = resource(&field.attrs, text, base)
                {
                    self.resources.push(resource);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> Option<Entry> {
        if self.id.is_empty() {
            return None;
        }
        let title = self.title.unwrap_or_else(|| self.id.clone());
        Some(if self.folder {
            Entry::Folder(Folder {
                id: self.id,
                title,
                child_count: self.child_count,
            })
        } else {
            Entry::Item(Item {
                id: self.id,
                title,
                artist: self.artist.or(self.artist_in_role).or(self.creator),
                album: self.album,
                album_artist: self.album_artist,
                genre: self.genre,
                track_number: self.track_number,
                art_url: self.art_url,
                audio: self
                    .class
                    .is_some_and(|class| class.starts_with("object.item.audioItem")),
                resources: self.resources,
            })
        })
    }
}

/// Keeps the first text that says something.
fn keep(slot: &mut Option<String>, text: &str) {
    if slot.is_none() && !text.is_empty() {
        *slot = Some(capped(text, MAX_TEXT_CHARS).to_string());
    }
}

/// The value of the attribute `name` (looked for without prefix, in any case).
fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(key, _)| xml::local(key).eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The whole address `text` stands for in a document at `base`. A space that was left
/// as it is gets its escape: some servers write the names of their files into it.
fn http_url(base: &Url, text: &str) -> Option<String> {
    if text.is_empty() {
        return None; // would stand for the document itself
    }
    let url = base.join(&text.replace(' ', "%20")).ok()?;
    may_lead_to(&url, base).then(|| url.to_string())
}

/// Whether an address a server's document names (where it is asked, a song, a cover)
/// may be followed from the document at `from`. A server on the network does not send
/// the app to this device's own services (the search for servers takes no such
/// address either, see `ssdp`); one on this device may. Other hosts are followed: some
/// servers hand out their songs from another one.
fn may_lead_to(url: &Url, from: &Url) -> bool {
    !http::is_this_device(&url.host) || http::is_this_device(&from.host)
}

/// Reads a `<res>`: `None` unless it is fetched with a plain HTTP GET.
fn resource(attrs: &[(String, String)], text: &str, base: &Url) -> Option<Resource> {
    // protocolInfo is `protocol:network:format:more`.
    let mut info = attr(attrs, "protocolInfo")?.splitn(4, ':');
    if !info.next()?.trim().eq_ignore_ascii_case("http-get") {
        return None;
    }
    let _network = info.next()?;
    let mime = info.next().unwrap_or_default().trim().to_ascii_lowercase();
    let converted = info
        .next()
        .unwrap_or_default()
        .split(';')
        .any(|flag| flag.trim().eq_ignore_ascii_case("DLNA.ORG_CI=1"));
    let number = |name| attr(attrs, name).map(str::trim);
    Some(Resource {
        url: http_url(base, text)?,
        mime,
        size: number("size").and_then(|size| size.parse().ok()),
        duration_ms: number("duration").and_then(parse_duration),
        sample_rate: number("sampleFrequency").and_then(|rate| rate.parse().ok()),
        bit_depth: number("bitsPerSample").and_then(|bits| bits.parse().ok()),
        channels: number("nrAudioChannels").and_then(|channels| channels.parse().ok()),
        converted,
    })
}

/// The formats the player decodes, as far as a server's words can tell them apart.
#[derive(Clone, Copy, PartialEq)]
enum Format {
    Flac,
    Wav,
    Aiff,
    Dsf,
    Dff,
    Mp4,
    Mp3,
    Ogg,
    Opus,
    WavPack,
    Ape,
    Matroska,
}

impl Format {
    /// MP4 holds ALAC as well as AAC and the server does not say which, so it is
    /// ranked with the lossy formats: a FLAC or WAV of the same song goes first. So is
    /// Matroska (WebM is one), which holds anything.
    fn lossless(self) -> bool {
        matches!(
            self,
            Format::Flac
                | Format::Wav
                | Format::Aiff
                | Format::Dsf
                | Format::Dff
                | Format::WavPack
                | Format::Ape
        )
    }

    fn of_mime(mime: &str) -> Option<Format> {
        Some(match mime {
            "audio/flac" | "audio/x-flac" => Format::Flac,
            "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => Format::Wav,
            "audio/aiff" | "audio/x-aiff" => Format::Aiff,
            "audio/x-dsf" | "audio/dsf" => Format::Dsf,
            "audio/x-dff" | "audio/dff" | "audio/x-dsd" | "audio/dsd" => Format::Dff,
            // Not `audio/aac`: that is AAC without the MP4 around it (ADTS), which
            // the player does not read.
            "audio/mp4" | "audio/x-m4a" | "audio/m4a" => Format::Mp4,
            "audio/mpeg" | "audio/mp3" => Format::Mp3,
            "audio/ogg" | "audio/x-ogg" | "application/ogg" => Format::Ogg,
            "audio/opus" | "audio/x-opus" => Format::Opus,
            "audio/x-wavpack" | "audio/wavpack" => Format::WavPack,
            "audio/x-ape" | "audio/ape" | "audio/x-monkeys-audio" => Format::Ape,
            "audio/x-matroska" | "audio/matroska" | "audio/webm" => Format::Matroska,
            _ => return None,
        })
    }

    fn of_extension(extension: &str) -> Option<Format> {
        Some(match extension.to_ascii_lowercase().as_str() {
            "flac" => Format::Flac,
            "wav" => Format::Wav,
            "aif" | "aiff" => Format::Aiff,
            "dsf" => Format::Dsf,
            "dff" => Format::Dff,
            "m4a" | "mp4" => Format::Mp4,
            "mp3" => Format::Mp3,
            "ogg" | "oga" => Format::Ogg,
            "opus" => Format::Opus,
            "wv" => Format::WavPack,
            "ape" => Format::Ape,
            "mka" | "webm" => Format::Matroska,
            _ => return None,
        })
    }

    /// What a server calls a file of this format.
    fn mime(self) -> &'static str {
        match self {
            Format::Flac => "audio/flac",
            Format::Wav => "audio/wav",
            Format::Aiff => "audio/aiff",
            Format::Dsf => "audio/x-dsf",
            Format::Dff => "audio/x-dff",
            Format::Mp4 => "audio/mp4",
            Format::Mp3 => "audio/mpeg",
            Format::Ogg => "audio/ogg",
            Format::Opus => "audio/opus",
            Format::WavPack => "audio/x-wavpack",
            Format::Ape => "audio/x-ape",
            Format::Matroska => "audio/x-matroska",
        }
    }

    fn of(resource: &Resource, audio: bool) -> Option<Format> {
        if resource.converted {
            return None;
        }
        // Parameters (`;rate=44100`) are not part of the type.
        let mime = resource.mime.split(';').next().unwrap_or_default().trim();
        if let Some(format) = Format::of_mime(mime) {
            return Some(format);
        }
        // A type that says nothing: the name of the file is the next best witness.
        // Only for songs; a film's `.mp4` is not for the player. Types that do say
        // something (`audio/L16`: samples without a header) are taken at their word,
        // whatever the address ends with.
        let says_nothing = matches!(
            mime,
            "" | "*"
                | "*/*"
                | "audio/*"
                | "audio/unknown"
                | "audio/x-unknown"
                | "application/octet-stream"
                | "binary/octet-stream"
        );
        if !(audio && says_nothing) {
            return None;
        }
        let path = Url::parse(&resource.url).ok()?.path;
        let path = path.split('?').next().unwrap_or_default();
        let (_, extension) = path.rsplit_once('.')?;
        Format::of_extension(extension)
    }
}

/// The resource to play: the original file in a format the player decodes, if the
/// item offers one.
///
/// Lossless formats go before lossy ones; among equals the first listed wins (servers
/// list the file itself first). Conversions the server would make on request are
/// never chosen, nor is raw PCM (`audio/L16`), which says too little about itself.
/// The type a server would give a music file of this name (by its extension), for
/// files that come without one: those of a network folder. `None`: not a file the
/// player reads.
pub fn type_of_name(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    let extension = extension.to_ascii_lowercase();
    // (The older MPEG layers and audiobooks, which a media server's types do not
    // tell apart from their kin.)
    let format = match extension.as_str() {
        "mp2" | "mp1" => Format::Mp3,
        "m4b" => Format::Mp4,
        other => Format::of_extension(other)?,
    };
    Some(format.mime())
}

pub fn best_resource(item: &Item) -> Option<&Resource> {
    item.resources
        .iter()
        .filter_map(|resource| Some((resource, Format::of(resource, item.audio)?)))
        // `min_by_key` returns the first of equals.
        .min_by_key(|(_, format)| !format.lossless())
        .map(|(resource, _)| resource)
}

/// "1:02:03.500" -> milliseconds.
///
/// Also read: `M:SS` and plain seconds, which some servers write. `None` for what is
/// no duration (a sign, letters, a fraction written as `1/2`).
pub fn parse_duration(text: &str) -> Option<u64> {
    let mut fields = text.trim().rsplit(':');
    let seconds = fields.next()?;
    let minutes = fields.next();
    let hours = fields.next();
    if fields.next().is_some() {
        return None;
    }
    let whole = |digits: &str| -> Option<u64> {
        // `parse` alone would also take a sign.
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    };
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // The first three digits after the point are the milliseconds.
    let millis = (0..3).fold(0, |millis, at| {
        let digit = fraction.as_bytes().get(at).map_or(0, |digit| digit - b'0');
        millis * 10 + u64::from(digit)
    });
    let hours = hours.map_or(Some(0), whole)?;
    let minutes = minutes.map_or(Some(0), whole)?;
    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(whole(seconds)?.checked_mul(1000)?)?
        .checked_add(millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (text, expected) in [
            ("1:02:03.500", Some(3_723_500)),
            ("0:03:25", Some(205_000)),
            ("0:03:25.0", Some(205_000)),
            ("0:00:00.007", Some(7)),
            ("0:00:01.5", Some(1_500)),
            ("0:00:01.23456", Some(1_234)),
            ("0:00:01.", Some(1_000)),
            ("3:25", Some(205_000)),
            ("75", Some(75_000)),
            (" 0:00:10.000 ", Some(10_000)),
            ("100:00:00", Some(360_000_000)),
            ("", None),
            (":", None),
            ("1::3", None),
            ("0:0:0:1", None),
            ("-0:00:01", None),
            ("0:00:+1", None),
            ("0:00:01.1/2", None),
            ("0:00:.5", None),
            ("abc", None),
            ("99999999999999999999:00:00", None),
            ("18446744073709551615:00:00", None),
        ] {
            assert_eq!(parse_duration(text), expected, "{text:?}");
        }
    }

    fn base() -> Url {
        Url::parse("http://10.0.0.2:8200/ctl/ContentDir").unwrap()
    }

    fn description(body: &str) -> Result<Server, NetError> {
        let location = "http://10.0.0.2:8200/rootDesc.xml";
        parse_description(body, location, &Url::parse(location).unwrap())
    }

    #[test]
    fn a_description_names_the_device_that_has_the_content_directory() {
        let server = description(
            "<root><device><friendlyName>Router</friendlyName><UDN>uuid:router</UDN>\
             <serviceList><service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1\
             </serviceType><controlURL>/l3f</controlURL></service></serviceList>\
             <deviceList><device><friendlyName>Media</friendlyName><UDN>uuid:media</UDN>\
             <serviceList><service>\
             <serviceType>urn:schemas-upnp-org:service:ContentDirectory:2</serviceType>\
             <controlURL>cd/control</controlURL></service></serviceList></device></deviceList>\
             </device></root>",
        )
        .unwrap();
        assert_eq!(server.name, "Media");
        assert_eq!(server.udn, "uuid:media");
        assert_eq!(server.control_url, "http://10.0.0.2:8200/cd/control");
    }

    /// A server on the network cannot send the app to this device's own services: an
    /// address base, a control address, a song or a cover there is not taken. One on
    /// this device may name it; another host on the network is followed.
    #[test]
    fn a_server_does_not_lead_to_this_device() {
        let content = |base: &str, control: &str| {
            format!(
                "<root>{base}<device><serviceList><service>\
                 <serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>\
                 <controlURL>{control}</controlURL></service></serviceList></device></root>"
            )
        };
        // An address base on this device is left aside: the description's own is used.
        let server =
            description(&content("<URLBase>http://127.0.0.1:631/</URLBase>", "/cd")).unwrap();
        assert_eq!(server.control_url, "http://10.0.0.2:8200/cd");
        assert!(description(&content("", "http://localhost:631/cd")).is_err());
        assert!(description(&content("", "http://[::1]:631/cd")).is_err());
        let elsewhere = description(&content("", "http://10.0.0.9:9000/cd")).unwrap();
        assert_eq!(elsewhere.control_url, "http://10.0.0.9:9000/cd");
        // Songs and covers.
        assert_eq!(http_url(&base(), "http://127.0.0.1:631/x.jpg"), None);
        assert_eq!(http_url(&base(), "http://0.0.0.0:80/a.flac"), None);
        assert_eq!(
            http_url(&base(), "http://10.0.0.3/a.flac").as_deref(),
            Some("http://10.0.0.3/a.flac")
        );
        // A server on this device itself names its own addresses.
        let here = Url::parse("http://127.0.0.1:8200/ctl").unwrap();
        assert_eq!(
            http_url(&here, "/a.flac").as_deref(),
            Some("http://127.0.0.1:8200/a.flac")
        );
        let location = "http://127.0.0.1:8200/rootDesc.xml";
        let server = parse_description(
            &content("", "/cd"),
            location,
            &Url::parse(location).unwrap(),
        )
        .unwrap();
        assert_eq!(server.control_url, "http://127.0.0.1:8200/cd");
    }

    #[test]
    fn a_description_without_names_still_gives_a_server() {
        let server = description(
            "<root><device><serviceList><service>\
             <serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>\
             <controlURL>/ctl</controlURL></service></serviceList></device></root>",
        )
        .unwrap();
        assert_eq!(server.name, "10.0.0.2");
        assert_eq!(server.udn, "http://10.0.0.2:8200/rootDesc.xml");
    }

    #[test]
    fn an_answer_is_a_result_or_an_error() {
        let answer = parse_answer(
            "<s:Envelope><s:Body><u:BrowseResponse><Result>&lt;DIDL-Lite/&gt;</Result>\
             <NumberReturned>0</NumberReturned><TotalMatches>12</TotalMatches>\
             </u:BrowseResponse></s:Body></s:Envelope>",
        );
        assert_eq!(answer.result.as_deref(), Some("<DIDL-Lite/>"));
        assert_eq!(answer.total, Some(12));
        assert_eq!(answer.returned, Some(0));
        assert_eq!(answer.error, None);

        let empty = parse_answer("<a><Result></Result><TotalMatches>x</TotalMatches></a>");
        assert_eq!(empty.result.as_deref(), Some(""));
        assert_eq!(empty.total, None);
        assert_eq!(empty.returned, None);

        let fault = |detail: &str| {
            parse_answer(&format!(
                "<s:Envelope><s:Body><s:Fault><faultcode>s:Client</faultcode>\
                 <faultstring>UPnPError</faultstring><detail>{detail}</detail></s:Fault>\
                 </s:Body></s:Envelope>"
            ))
            .error
        };
        assert_eq!(
            fault(
                "<UPnPError><errorCode>701</errorCode>\
                 <errorDescription>No such object</errorDescription></UPnPError>"
            )
            .as_deref(),
            Some("No such object")
        );
        assert_eq!(
            fault("<UPnPError><errorCode>701</errorCode></UPnPError>").as_deref(),
            Some("701")
        );
        assert_eq!(fault("").as_deref(), Some("UPnPError"));
        assert_eq!(
            parse_answer("<Envelope><Body><Fault/></Body></Envelope>")
                .error
                .as_deref(),
            Some("the command failed")
        );
    }

    /// A list tells how far it was read: how many of its entries to their end,
    /// those that were left out too, and whether it ended where it should, inside
    /// an entry, or between two. The page after it is asked for by that.
    #[test]
    fn a_list_tells_how_far_it_was_read() {
        let read = |list: &str| {
            let list = read_didl(list, &base());
            (list.entries.len(), list.read, list.ended)
        };
        let broken = |in_an_entry: bool| Ended::Broken { in_an_entry };
        // An entry without an id is left out, and was read all the same.
        assert_eq!(
            read("<DIDL-Lite><item id=\"1\"/><item/><container id=\"3\"/></DIDL-Lite>"),
            (2, 3, Ended::Whole)
        );
        // A list that holds nothing, and none at all.
        assert_eq!(read("<DIDL-Lite></DIDL-Lite>"), (0, 0, Ended::Whole));
        assert_eq!(read(""), (0, 0, Ended::Whole));
        // A list that is not closed: its entries were read, none was cut.
        assert_eq!(read("<DIDL-Lite><item id=\"1\"/>"), (1, 1, broken(false)));
        assert_eq!(read("<DIDL-Lite>"), (0, 0, broken(false)));
        // One whose next entry has a tag that is not XML: not read from there.
        assert_eq!(
            read("<DIDL-Lite><item id=\"1\"/><item id=\"2\" restricted><dc:title>Two"),
            (1, 1, broken(false))
        );
        // One that ends in an entry, or whose entry is not XML.
        assert_eq!(
            read("<DIDL-Lite><item id=\"1\"/><item id=\"2\"><dc:ti"),
            (1, 1, broken(true))
        );
        assert_eq!(
            read("<DIDL-Lite><item id=\"1\"><dc:title>One</dc:creator></item></DIDL-Lite>"),
            (0, 0, broken(true))
        );
        // More entries than are taken from one list.
        let long = format!(
            "<DIDL-Lite>{}</DIDL-Lite>",
            "<item/><item id=\"1\"/>".repeat(MAX_ENTRIES + 1)
        );
        assert_eq!(
            read(&long),
            (MAX_ENTRIES, 2 * MAX_ENTRIES as u32, Ended::Full)
        );
    }

    fn resource(mime: &str, url: &str) -> Resource {
        Resource {
            url: url.to_string(),
            mime: mime.to_string(),
            size: None,
            duration_ms: None,
            sample_rate: None,
            bit_depth: None,
            channels: None,
            converted: false,
        }
    }

    fn item(audio: bool, resources: Vec<Resource>) -> Item {
        Item {
            id: "1".into(),
            title: "t".into(),
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            track_number: None,
            art_url: None,
            audio,
            resources,
        }
    }

    #[test]
    fn every_decodable_type_is_known() {
        for mime in [
            "audio/flac",
            "audio/x-flac",
            "audio/wav",
            "audio/x-wav",
            "audio/wave",
            "audio/aiff",
            "audio/x-aiff",
            "audio/mp4",
            "audio/x-m4a",
            "audio/m4a",
            "audio/mpeg",
            "audio/mp3",
            "audio/ogg",
            "audio/x-ogg",
            "application/ogg",
            "audio/x-dsf",
            "audio/dsf",
            "audio/x-dff",
            "audio/dff",
            "audio/x-dsd",
            "audio/dsd",
            "audio/opus",
            "audio/x-wavpack",
            "audio/x-ape",
            "audio/x-matroska",
            "audio/matroska",
            "audio/webm",
        ] {
            let item = item(true, vec![resource(mime, "http://h/x")]);
            assert!(best_resource(&item).is_some(), "{mime}");
        }
        for mime in [
            "audio/aac",
            "audio/l16",
            "audio/l16;rate=44100;channels=2",
            "audio/l24",
            "audio/x-ms-wma",
            "audio/x-tta",
            "video/mp4",
            "video/webm",
            "video/x-matroska",
            "image/jpeg",
            "text/plain",
        ] {
            // Not even when the address looks like a file the player reads.
            let item = item(true, vec![resource(mime, "http://h/x.flac")]);
            assert!(best_resource(&item).is_none(), "{mime}");
        }
    }

    #[test]
    fn a_type_that_says_nothing_leaves_it_to_the_file_name() {
        let named = |mime: &str, url: &str, audio: bool| {
            best_resource(&item(audio, vec![resource(mime, url)])).is_some()
        };
        assert!(named(
            "application/octet-stream",
            "http://h/a/song.FLAC",
            true
        ));
        assert!(named("audio/*", "http://h/song.m4a?session=1.2", true));
        assert!(named("", "http://h/song.dsf", true));
        assert!(!named(
            "application/octet-stream",
            "http://h/song.wma",
            true
        ));
        assert!(!named("application/octet-stream", "http://h/song", true));
        assert!(!named(
            "application/octet-stream",
            "http://h/get?file=song.flac",
            true
        ));
        // A film is not played for having a name the player knows.
        assert!(!named(
            "application/octet-stream",
            "http://h/film.mp4",
            false
        ));
        assert!(named("audio/mp4", "http://h/film.mp4", false));
    }

    #[test]
    fn lossless_goes_first_and_then_the_order_listed() {
        let pick = |resources: Vec<Resource>| {
            best_resource(&item(true, resources)).map(|resource| resource.url.clone())
        };
        assert_eq!(
            pick(vec![
                resource("audio/mpeg", "http://h/1"),
                resource("audio/mp4", "http://h/2"),
                resource("audio/x-wav", "http://h/3"),
                resource("audio/flac", "http://h/4"),
            ])
            .as_deref(),
            Some("http://h/3")
        );
        assert_eq!(
            pick(vec![
                resource("audio/mp4", "http://h/1"),
                resource("audio/mpeg", "http://h/2"),
            ])
            .as_deref(),
            Some("http://h/1")
        );
        let mut converted = resource("audio/flac", "http://h/1");
        converted.converted = true;
        assert_eq!(
            pick(vec![
                converted.clone(),
                resource("audio/mpeg", "http://h/2")
            ])
            .as_deref(),
            Some("http://h/2")
        );
        assert_eq!(pick(vec![converted]), None);
        assert_eq!(pick(Vec::new()), None);
    }

    fn resource_from(attrs: &[(String, String)]) -> Option<Resource> {
        super::resource(attrs, "/media/1.flac", &base())
    }

    #[test]
    fn a_resource_is_read_from_its_attributes() {
        let attrs = |info: &str| {
            vec![
                ("protocolInfo".to_string(), info.to_string()),
                ("size".to_string(), "1234".to_string()),
                ("duration".to_string(), "0:01:00.250".to_string()),
                ("sampleFrequency".to_string(), "96000".to_string()),
                ("bitsPerSample".to_string(), "24".to_string()),
                ("nrAudioChannels".to_string(), "2".to_string()),
            ]
        };
        assert_eq!(
            resource_from(&attrs("http-get:*:Audio/FLAC:DLNA.ORG_OP=01;DLNA.ORG_CI=0")),
            Some(Resource {
                url: "http://10.0.0.2:8200/media/1.flac".into(),
                mime: "audio/flac".into(),
                size: Some(1234),
                duration_ms: Some(60_250),
                sample_rate: Some(96_000),
                bit_depth: Some(24),
                channels: Some(2),
                converted: false,
            })
        );
        let converted = resource_from(&attrs(
            "http-get:*:audio/mpeg:DLNA.ORG_PN=MP3;DLNA.ORG_CI=1",
        ));
        assert!(converted.is_some_and(|resource| resource.converted));
        assert_eq!(resource_from(&attrs("rtsp-rtp-udp:*:audio/flac:*")), None);
        assert_eq!(resource_from(&attrs("http-get")), None);
        assert_eq!(resource_from(&[]), None);
    }
}

//! Answering a server that asks who is there (HTTP status 401): Digest where the
//! server offers it, which proves the password without sending it (over `http://`
//! whoever answers at the address still gets a hash of it that a short or common
//! password can be guessed back from: the form says so), and Basic
//! otherwise, which sends it: only over `https://`, inside the encrypted connection.
//! Over `http://` it would go as good as in the open, to whoever answers at that
//! address, so a server that takes nothing but Basic is not answered there
//! ([`wants_the_password_itself`]), and the listener is told to use its `https://`
//! address.
//!
//! What a server asked is remembered for as long as the app runs, and the next
//! request to it is answered before it asks: a song read from a share is many
//! requests, and each would otherwise be made twice. What is remembered is the
//! server's question, never the password.
//!
//! A name and password that a server has refused are not given to it again for a
//! while ([`note_refused`]): a NAS counts failed sign-ins and shuts out the device
//! that fails too often, and a queue of songs would otherwise fail twice for each.
//! That is kept for each password on its own (by its hash): two folders of one
//! server may be kept under one name with two passwords, the one of today and the
//! one before it was changed there, and the right one being taken says nothing of
//! the other.
use md5::{Digest as _, Md5};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// The longest challenge that is read, and how many of its fields.
const MAX_CHALLENGE_BYTES: usize = 4096;
const MAX_FIELDS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hash {
    Md5,
    Sha256,
}

impl Hash {
    fn of(self, text: &str) -> String {
        let bytes: Vec<u8> = match self {
            Hash::Md5 => Md5::digest(text.as_bytes()).to_vec(),
            Hash::Sha256 => ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
                .as_ref()
                .to_vec(),
        };
        bytes.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
    }

    fn name(self) -> &'static str {
        match self {
            Hash::Md5 => "MD5",
            Hash::Sha256 => "SHA-256",
        }
    }
}

/// What a Digest challenge says.
#[derive(Debug, Default, PartialEq, Eq)]
struct Challenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    /// Whether "auth" is among the kinds of protection offered.
    qop_auth: bool,
    /// Whether any kind of protection is named at all.
    qop_named: bool,
    algorithm: Option<String>,
}

/// The fields of `name=value, name="value"` after a scheme's name.
fn fields(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() && found.len() < MAX_FIELDS {
        let Some(equals) = rest.find('=') else { break };
        let name = rest[..equals].trim().trim_start_matches(',').trim();
        rest = rest[equals + 1..].trim_start();
        let value;
        if let Some(quoted) = rest.strip_prefix('"') {
            let mut text = String::new();
            let mut chars = quoted.char_indices();
            let mut end = quoted.len();
            while let Some((at, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            text.push(escaped);
                        }
                    }
                    '"' => {
                        end = at + 1;
                        break;
                    }
                    _ => text.push(c),
                }
            }
            value = text;
            rest = quoted.get(end..).unwrap_or("");
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].trim().to_string();
            rest = &rest[end..];
        }
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            found.push((name.to_ascii_lowercase(), value));
        }
        rest = rest.trim_start().trim_start_matches(',').trim_start();
    }
    found
}

/// The scheme of a challenge and what follows it.
fn scheme(challenge: &str) -> (&str, &str) {
    let challenge = challenge.trim();
    match challenge.split_once(char::is_whitespace) {
        Some((scheme, rest)) => (scheme, rest),
        None => (challenge, ""),
    }
}

fn digest_challenge(text: &str) -> Option<Challenge> {
    let mut challenge = Challenge::default();
    let mut nonce = None;
    for (name, value) in fields(text) {
        match name.as_str() {
            "realm" => challenge.realm = value,
            "nonce" => nonce = Some(value),
            "opaque" => challenge.opaque = Some(value),
            "algorithm" => challenge.algorithm = Some(value),
            "qop" => {
                challenge.qop_named = true;
                challenge.qop_auth = value
                    .split(',')
                    .any(|kind| kind.trim().eq_ignore_ascii_case("auth"));
            }
            _ => {}
        }
    }
    challenge.nonce = nonce?;
    Some(challenge)
}

/// A value inside double quotes.
fn quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Whether a value can stand in a header (no line break in it, nothing that would
/// begin another header).
fn sendable(value: &str) -> bool {
    !value.chars().any(|c| c.is_control())
}

/// What makes one answer to a challenge differ from the next.
#[derive(Clone, Copy)]
struct Turn<'a> {
    /// A random value of the client's.
    cnonce: &'a str,
    /// The how-manieth answer to this challenge this is (a server may refuse a count
    /// it has seen: an answer that was overheard cannot be sent again).
    count: u32,
}

fn digest_answer(
    challenge: &Challenge,
    hash: Hash,
    user: &str,
    password: &str,
    method: &str,
    uri: &str,
    turn: Turn<'_>,
) -> Option<String> {
    let Turn { cnonce, count } = turn;
    if challenge.qop_named && !challenge.qop_auth {
        // Only "auth-int" (the body is hashed too) is offered: not spoken here.
        return None;
    }
    let ha1 = hash.of(&format!("{user}:{}:{password}", challenge.realm));
    let ha2 = hash.of(&format!("{method}:{uri}"));
    let mut header = format!(
        "Digest username={}, realm={}, nonce={}, uri={}, algorithm={}",
        quoted(user),
        quoted(&challenge.realm),
        quoted(&challenge.nonce),
        quoted(uri),
        hash.name(),
    );
    let response = if challenge.qop_auth {
        let nc = format!("{count:08x}");
        let _ = write!(header, ", qop=auth, nc={nc}, cnonce={}", quoted(cnonce));
        hash.of(&format!(
            "{ha1}:{}:{nc}:{cnonce}:auth:{ha2}",
            challenge.nonce
        ))
    } else {
        hash.of(&format!("{ha1}:{}:{ha2}", challenge.nonce))
    };
    let _ = write!(header, ", response=\"{response}\"");
    if let Some(opaque) = &challenge.opaque {
        let _ = write!(header, ", opaque={}", quoted(opaque));
    }
    Some(header)
}

/// Base64, as `Authorization: Basic` wants it.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(ALPHABET[(group >> shift) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A random value of the client's for a Digest answer.
fn client_nonce() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 16];
    if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
        // No system randomness: the value only has to differ from request to request.
        for byte in &mut bytes {
            *byte = fastrand::u8(..);
        }
    }
    bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// The `Authorization` header that answers a server's challenges (the values of its
/// `WWW-Authenticate` headers) for `user` and `password`, for the request `method` to
/// `uri` (path and query), as over a TLS connection. `None` when nothing the server
/// offers is spoken here, or when name or password cannot be sent in a header.
#[cfg(test)]
pub(super) fn answer(
    challenges: &[String],
    user: &str,
    password: &str,
    method: &str,
    uri: &str,
) -> Option<String> {
    answer_counted(challenges, user, password, method, uri, 1, true)
}

/// The most servers and names whose questions are remembered, and the most names
/// and passwords of which it is remembered what a server made of them.
const MAX_REMEMBERED: usize = 64;

/// What a server asked the last time, and how often it has been answered.
struct Asked {
    challenges: Vec<String>,
    answers: u32,
}

/// Refusals in a row of different addresses, by a server that took the name and
/// password earlier in this run, that are taken to say the password is no longer
/// right (it was changed on the server): one address alone, however often, is a
/// folder the name has no right to.
const REFUSALS_THAT_SAY_THE_PASSWORD: u32 = 2;

/// By server and name ("https://host:port" and who is there as).
static ASKED: LazyLock<Mutex<HashMap<(String, String), Asked>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long a name and password that were refused are not given again.
const REFUSED_FOR: Duration = Duration::from_secs(600);

/// What has become of one name and password at a server in this run.
#[derive(Default)]
struct Standing {
    /// The server has taken an answer made with them.
    accepted: bool,
    /// Refusals since the server last took one (see [`note_refused`]).
    refusals: u32,
    /// The address the last of them was for: the same one refused again (a song
    /// opened ahead, and again when its turn comes) is still one address.
    refused_path: Option<String>,
    /// Since when they are held back: the server refused them in a way that says
    /// they are not right.
    held_since: Option<Instant>,
}

impl Standing {
    /// Whether they are held back at `now`. Once the while is over they are tried
    /// once more, and held back again at the first refusal: the server has taken
    /// nothing of them since.
    fn is_held_at(&self, now: Instant) -> bool {
        self.held_since
            .is_some_and(|since| now.saturating_duration_since(since) < REFUSED_FOR)
    }

    fn is_held(&self) -> bool {
        self.is_held_at(Instant::now())
    }
}

/// Server, name, and the password by its hash (the password itself is never
/// remembered).
type Account = (String, String, [u8; 32]);

/// By server, name and password. Not by server and name alone: what the server
/// makes of one password (it took it, it refused it) would then pass for what it
/// makes of another, and a password it refused would be given to it again as soon
/// as another one of the same name had been asked about.
static STANDING: LazyLock<Mutex<HashMap<Account, Standing>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn hash_of(password: &str) -> [u8; 32] {
    let mut hash = [0u8; 32];
    hash.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, password.as_bytes()).as_ref());
    hash
}

fn account(server: &str, user: &str, password: &str) -> Account {
    (server.to_string(), user.to_string(), hash_of(password))
}

/// The standing of `account`, to be written to: made anew when there is none, with
/// room made for it when there are as many as are remembered.
fn standing_of(standing: &mut HashMap<Account, Standing>, account: Account) -> &mut Standing {
    if !standing.contains_key(&account) {
        make_room(standing);
    }
    standing.entry(account).or_default()
}

/// Makes room for one more when [`MAX_REMEMBERED`] are remembered. What says
/// nothing any more goes first (a password that is neither held back nor one the
/// server took), then the passwords the server took (the next refusal of such a one
/// counts at once: the careful side), and one that is held back only when all of
/// them are: the one held the longest. Forgetting one of those sooner would give a
/// refused password back to the server.
fn make_room(standing: &mut HashMap<Account, Standing>) {
    if standing.len() < MAX_REMEMBERED {
        return;
    }
    standing.retain(|_, found| found.is_held() || found.accepted);
    if standing.len() < MAX_REMEMBERED {
        return;
    }
    standing.retain(|_, found| found.is_held());
    if standing.len() < MAX_REMEMBERED {
        return;
    }
    let longest = standing
        .iter()
        .min_by_key(|(_, found)| found.held_since)
        .map(|(account, _)| account.clone());
    if let Some(longest) = longest {
        standing.remove(&longest);
    }
}

/// Whether `user` and `password` are being held back from `server`.
fn is_refused(server: &str, user: &str, password: &str) -> bool {
    STANDING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&account(server, user, password))
        .is_some_and(Standing::is_held)
}

/// The fields named `wanted` of the Digest challenges among `challenges`.
fn digest_fields(challenges: &[String], wanted: &str) -> Vec<String> {
    challenges
        .iter()
        .flat_map(|c| challenges_of(c))
        .filter_map(|c| {
            let (name, rest) = scheme(&c);
            name.eq_ignore_ascii_case("digest").then(|| fields(rest))
        })
        .flatten()
        .filter_map(|(name, value)| (name == wanted).then_some(value))
        .collect()
}

/// Whether the server says that its question had grown old: the answer was right.
fn says_stale(challenges: &[String]) -> bool {
    digest_fields(challenges, "stale")
        .iter()
        .any(|value| value.eq_ignore_ascii_case("true"))
}

/// Whether a server asks `now` what it asked `before`. Of a Digest question the
/// nonce says it: the rest need not be written the same (the first asking of a new
/// nonce says `stale`, the next ones do not).
fn is_same_question(before: &[String], now: &[String]) -> bool {
    let nonces = digest_fields(now, "nonce");
    before == now || !nonces.is_empty() && nonces == digest_fields(before, "nonce")
}

/// The server answered 401 to an answer made for what it had just asked: name or
/// password is not right. They are not given to it again for [`REFUSED_FOR`] (the
/// requests are made as nobody), until the listener tries them anew ([`try_anew`]).
/// Another password of the same name is another matter: it is tried at once, and
/// it does not bring this one back.
///
/// Not at once when the server took this very password earlier in this run: one
/// refusal is then of one address (a folder the name has no right to), and the rest
/// goes on working. A second address refused with nothing taken between them is the
/// password that was changed on the server: given on, each song of a queue would be
/// two more failed sign-ins, and a NAS shuts out a device after ten or so. And not
/// when the server says its question had grown old (`stale`): the answer was right.
pub(super) fn note_refused(
    server: &str,
    path: &str,
    challenges: &[String],
    user: &str,
    password: &str,
) {
    if says_stale(challenges) {
        return;
    }
    let mut standing = STANDING.lock().unwrap_or_else(|p| p.into_inner());
    let found = standing_of(&mut standing, account(server, user, password));
    if found.accepted {
        if found.refused_path.as_deref() != Some(path) {
            found.refusals += 1;
            found.refused_path = Some(path.to_string());
        }
        if found.refusals < REFUSALS_THAT_SAY_THE_PASSWORD {
            return;
        }
        // (From now on as a password the server has taken nothing of: see
        // `refused_ahead`.)
        found.accepted = false;
        found.refusals = 0;
        found.refused_path = None;
    }
    // (What the server asked stays remembered: another password answers it ahead.)
    found.held_since = Some(Instant::now());
    drop(standing);
    tracing::warn!(
        "a server refused the name and password it was given: not given again for a while"
    );
}

/// Whether a 401 to a request that was answered ahead says that name or password
/// is not right: the server asks the very question that was answered (the same
/// nonce, not grown old), and it has not taken an answer made with this password in
/// this run. Answering it once more would be one more failed sign-in with the same
/// end.
pub(super) fn refused_ahead(
    server: &str,
    user: &str,
    password: &str,
    challenges: &[String],
) -> bool {
    let the_same_question = ASKED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(server.to_string(), user.to_string()))
        .is_some_and(|before| {
            before.challenges == challenges
                || !says_stale(challenges) && is_same_question(&before.challenges, challenges)
        });
    the_same_question
        && !STANDING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&account(server, user, password))
            .is_some_and(|found| found.accepted)
}

/// The server took an answer made with `password` (anything but 401 came back to a
/// request with one). They are not held back any longer, if they were: a request
/// that was on its way when another was refused has been taken, and the server's
/// yes is the later word.
pub(super) fn note_accepted(server: &str, user: &str, password: &str) {
    let mut standing = STANDING.lock().unwrap_or_else(|p| p.into_inner());
    let found = standing_of(&mut standing, account(server, user, password));
    found.accepted = true;
    found.refusals = 0;
    found.refused_path = None;
    found.held_since = None;
}

/// The listener is trying a name and password now (a folder's form): an earlier
/// refusal of them does not stand in the way. (Of them: another password of the
/// name that was refused stays held back.)
pub(super) fn try_anew(server: &str, user: &str, password: &str) {
    let mut standing = STANDING.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(found) = standing.get_mut(&account(server, user, password)) {
        found.held_since = None;
    }
}

/// Whether `challenges` (the values of a server's `WWW-Authenticate` headers) take
/// nothing but the password itself (Basic): no Digest that is spoken here is among
/// them. Over a connection that is not TLS such a server is not answered.
pub(super) fn wants_the_password_itself(challenges: &[String]) -> bool {
    let challenges: Vec<String> = challenges
        .iter()
        .filter(|c| c.len() <= MAX_CHALLENGE_BYTES)
        .flat_map(|c| challenges_of(c))
        .collect();
    let usable_digest = challenges.iter().any(|c| {
        let (name, rest) = scheme(c);
        name.eq_ignore_ascii_case("digest")
            && digest_challenge(rest).is_some_and(|challenge| {
                (!challenge.qop_named || challenge.qop_auth)
                    && challenge.algorithm.as_deref().is_none_or(|name| {
                        name.eq_ignore_ascii_case("MD5") || name.eq_ignore_ascii_case("SHA-256")
                    })
            })
    });
    !usable_digest && basic_realm(&challenges).is_some()
}

/// The realm of the Basic challenge among `challenges` (each one challenge), when
/// there is one.
fn basic_realm(challenges: &[String]) -> Option<String> {
    challenges.iter().find_map(|c| {
        let (name, rest) = scheme(c);
        name.eq_ignore_ascii_case("basic").then(|| {
            fields(rest)
                .into_iter()
                .find(|(name, _)| name == "realm")
                .map(|(_, realm)| realm)
                .unwrap_or_default()
        })
    })
}

/// The answer to a server that has just asked (`server`: its address up to the
/// path), which is remembered for [`answer_ahead`]. `None` when nothing it offers is
/// spoken here, when it wants the password itself and the address is not `https://`,
/// or while name and password count as refused.
pub(super) fn answer_asked(
    server: &str,
    challenges: &[String],
    user: &str,
    password: &str,
    method: &str,
    uri: &str,
) -> Option<String> {
    if is_refused(server, user, password) {
        return None;
    }
    let key = (server.to_string(), user.to_string());
    let mut asked = ASKED.lock().unwrap_or_else(|p| p.into_inner());
    // The very question that was answered before, asked again (of a folder this name
    // has no right to, say): the counting goes on. A server that keeps count takes
    // no number twice, and would refuse every answer from then on.
    let answers = asked
        .get(&key)
        .filter(|before| is_same_question(&before.challenges, challenges))
        .map_or(Some(1), |before| before.answers.checked_add(1))?;
    let secure = uri_is_secure(server);
    let answer = answer_counted(challenges, user, password, method, uri, answers, secure)?;
    if asked.len() >= MAX_REMEMBERED {
        asked.clear();
    }
    asked.insert(
        key,
        Asked {
            challenges: challenges.to_vec(),
            answers,
        },
    );
    Some(answer)
}

/// Whether a server's address ("https://host:port") is one that is reached over TLS.
fn uri_is_secure(server: &str) -> bool {
    server.starts_with("https://")
}

/// The answer to what `server` asked `user` the last time, for a request that is
/// about to be made: `None` when it has not asked since the app started. A server
/// that no longer takes the answer asks again, and is answered anew.
///
/// `secure`: the request goes over TLS, to a server whose certificate has been
/// checked by then. Over a connection that is not, only an answer that does not hold
/// the password is given (as when it is asked).
pub(super) fn answer_ahead(
    server: &str,
    user: &str,
    password: &str,
    method: &str,
    uri: &str,
    secure: bool,
) -> Option<String> {
    if is_refused(server, user, password) {
        return None;
    }
    let mut asked = ASKED.lock().unwrap_or_else(|p| p.into_inner());
    let asked = asked.get_mut(&(server.to_string(), user.to_string()))?;
    let answers = asked.answers.checked_add(1)?;
    let answer = answer_counted(
        &asked.challenges,
        user,
        password,
        method,
        uri,
        answers,
        secure && uri_is_secure(server),
    )?;
    asked.answers = answers;
    Some(answer)
}

/// The challenges of one `WWW-Authenticate` value, which may hold several
/// (`Basic realm="x", Digest realm="x", nonce="…"`): a new one begins where a word is
/// followed by something other than `=`.
fn challenges_of(header: &str) -> Vec<String> {
    // The parts between commas that are not inside quotes.
    let mut parts: Vec<&str> = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (at, c) in header.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                parts.push(&header[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&header[start..]);
    let mut challenges: Vec<String> = Vec::new();
    for part in parts
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
    {
        let (word, rest) = match part.split_once(char::is_whitespace) {
            Some((word, rest)) => (word, rest.trim_start()),
            None => (part, ""),
        };
        // "Digest realm=…" and a bare "Negotiate" begin a challenge; "realm=…" and
        // "nonce = …" go on with the one before.
        let begins = !word.contains('=') && !word.contains('"') && !rest.starts_with('=');
        match challenges.last_mut() {
            Some(last) if !begins => {
                last.push_str(", ");
                last.push_str(part);
            }
            _ => challenges.push(part.to_string()),
        }
    }
    challenges
}

fn answer_counted(
    challenges: &[String],
    user: &str,
    password: &str,
    method: &str,
    uri: &str,
    count: u32,
    // Over TLS: the password itself (Basic) may be given.
    secure: bool,
) -> Option<String> {
    if !sendable(user) || !sendable(password) {
        return None;
    }
    let challenges: Vec<String> = challenges
        .iter()
        .filter(|c| c.len() <= MAX_CHALLENGE_BYTES)
        .flat_map(|c| challenges_of(c))
        .collect();
    let digests: Vec<Challenge> = challenges
        .iter()
        .filter_map(|c| {
            let (name, rest) = scheme(c);
            name.eq_ignore_ascii_case("digest")
                .then(|| digest_challenge(rest))
                .flatten()
        })
        .collect();
    // The stronger hash first; "-sess" variants and anything unknown are passed over.
    for hash in [Hash::Sha256, Hash::Md5] {
        let fits = |challenge: &&Challenge| match challenge.algorithm.as_deref() {
            None => hash == Hash::Md5,
            Some(name) => name.eq_ignore_ascii_case(hash.name()),
        };
        if let Some(answer) = digests.iter().find(fits).and_then(|c| {
            let cnonce = client_nonce();
            let turn = Turn {
                cnonce: &cnonce,
                count,
            };
            digest_answer(c, hash, user, password, method, uri, turn)
        }) {
            return Some(answer);
        }
    }
    let basic = secure && basic_realm(&challenges).is_some();
    // A name with a colon in it cannot be told from the password in this scheme.
    (basic && !user.contains(':'))
        .then(|| format!("Basic {}", base64(format!("{user}:{password}").as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_padded_as_it_should_be() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("Aladdin:open sesame", "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded, "{plain}");
        }
    }

    /// The example of RFC 7616 (3.9.1), with both hashes.
    #[test]
    fn digest_answers_are_those_of_the_standard() {
        let challenge = |algorithm: &str| Challenge {
            realm: "http-auth@example.org".into(),
            nonce: "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v".into(),
            opaque: Some("FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS".into()),
            qop_auth: true,
            qop_named: true,
            algorithm: Some(algorithm.into()),
        };
        let cnonce = "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ";
        let answer = |hash: Hash| {
            digest_answer(
                &challenge(hash.name()),
                hash,
                "Mufasa",
                "Circle of Life",
                "GET",
                "/dir/index.html",
                Turn { cnonce, count: 1 },
            )
            .expect("an answer")
        };
        let md5 = answer(Hash::Md5);
        assert!(
            md5.contains("response=\"8ca523f5e9506fed4657c9700eebdbec\""),
            "{md5}"
        );
        assert!(md5.starts_with("Digest username=\"Mufasa\", realm=\"http-auth@example.org\""));
        assert!(md5.contains("qop=auth, nc=00000001"));
        assert!(md5.contains("opaque=\"FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS\""));
        let sha = answer(Hash::Sha256);
        assert!(
            sha.contains(
                "response=\"753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1\""
            ),
            "{sha}"
        );
        assert!(sha.contains("algorithm=SHA-256"));
    }

    /// Without "qop" the answer is the older, shorter one (RFC 2069's example).
    #[test]
    fn a_challenge_without_qop_gets_the_old_answer() {
        let challenge = Challenge {
            realm: "testrealm@host.com".into(),
            nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".into(),
            opaque: Some("5ccc069c403ebaf9f0171e9517f40e41".into()),
            ..Challenge::default()
        };
        let answer = digest_answer(
            &challenge,
            Hash::Md5,
            "Mufasa",
            "CircleOfLife",
            "GET",
            "/dir/index.html",
            Turn {
                cnonce: "unused",
                count: 1,
            },
        )
        .expect("an answer");
        assert!(
            answer.contains("response=\"1949323746fe6a43ef61f9606e7febea\""),
            "{answer}"
        );
        assert!(!answer.contains("qop"));
    }

    #[test]
    fn the_strongest_offer_that_is_spoken_is_taken() {
        let both = [
            "Basic realm=\"share\"".to_string(),
            "Digest realm=\"share\", nonce=\"abc\", qop=\"auth\", algorithm=MD5".to_string(),
            "Digest realm=\"share\", nonce=\"abc\", qop=\"auth\", algorithm=SHA-256".to_string(),
        ];
        let answer = answer(&both, "me", "word", "PROPFIND", "/dav/").expect("an answer");
        assert!(answer.starts_with("Digest ") && answer.contains("algorithm=SHA-256"));

        let basic = ["Basic realm=\"share\"".to_string()];
        assert_eq!(
            super::answer(&basic, "Aladdin", "open sesame", "GET", "/").as_deref(),
            Some("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==")
        );
        // Kinds that are not spoken, and values that cannot be sent.
        let other = [
            "Negotiate".to_string(),
            "Digest realm=\"r\", nonce=\"n\", algorithm=MD5-sess".to_string(),
            "Digest realm=\"r\", nonce=\"n\", qop=\"auth-int\"".to_string(),
        ];
        assert_eq!(super::answer(&other, "me", "word", "GET", "/"), None);
        assert_eq!(super::answer(&basic, "me", "wo\r\nrd", "GET", "/"), None);
        assert_eq!(super::answer(&basic, "m:e", "word", "GET", "/"), None);
        assert_eq!(super::answer(&[], "me", "word", "GET", "/"), None);
    }

    #[test]
    fn challenges_are_read_whatever_they_look_like() {
        let read = digest_challenge(
            "realm=\"a \\\"quoted\\\" realm\", nonce=abc123, qop=\"auth,auth-int\", opaque=\"\", stale=FALSE",
        )
        .expect("a challenge");
        assert_eq!(read.realm, "a \"quoted\" realm");
        assert_eq!(read.nonce, "abc123");
        assert!(read.qop_auth && read.qop_named);
        assert_eq!(read.opaque.as_deref(), Some(""));
        assert_eq!(digest_challenge("realm=\"no nonce\""), None);
        // Damaged: read as far as it goes, never a panic.
        for text in [
            "",
            "=",
            "nonce",
            "nonce=\"unterminated",
            ",,,,",
            "a=b=c,,=,\"\"\"",
            "nonce=\"\\",
        ] {
            let _ = digest_challenge(text);
            let _ = fields(text);
        }
        let name = quoted("a\"b\\c");
        assert_eq!(name, "\"a\\\"b\\\\c\"");
    }

    /// One header may hold several challenges. The one that proves the password
    /// without sending it is taken whatever comes first, and what was asked over a
    /// connection that is not encrypted is answered ahead only when the answer does
    /// not hold the password.
    #[test]
    fn several_challenges_on_one_line_are_told_apart() {
        let line =
            r#"Basic realm="a, b", Digest realm="x", qop="auth,auth-int", nonce="n1", Negotiate"#;
        assert_eq!(
            challenges_of(line),
            [
                r#"Basic realm="a, b""#,
                r#"Digest realm="x", qop="auth,auth-int", nonce="n1""#,
                "Negotiate",
            ]
        );
        assert_eq!(challenges_of(r#"Digest realm = "x", nonce="n""#).len(), 1);
        assert_eq!(challenges_of("Negotiate, Basic realm=\"x\"").len(), 2);
        assert!(challenges_of(" , ").is_empty());
        let both = [line.to_string()];
        let answer = answer(&both, "me", "word", "GET", "/").expect("an answer");
        assert!(answer.starts_with("Digest "), "{answer}");
        let negotiate = ["Negotiate, Basic realm=\"x\"".to_string()];
        let answer = super::answer(&negotiate, "me", "word", "GET", "/").expect("an answer");
        assert!(answer.starts_with("Basic "), "{answer}");

        // Remembered and answered ahead: Digest anywhere, Basic only over TLS.
        let digest = [r#"Digest realm="x", qop="auth", nonce="n2""#.to_string()];
        let basic = [r#"Basic realm="x""#.to_string()];
        assert!(answer_asked("http://plain.test", &digest, "me", "word", "GET", "/").is_some());
        let ahead = answer_ahead("http://plain.test", "me", "word", "GET", "/a", false).unwrap();
        assert!(
            ahead.contains("nc=00000002") && ahead.contains(r#"uri="/a""#),
            "{ahead}"
        );
        assert_eq!(
            answer_asked("http://basic.test", &basic, "me", "word", "GET", "/"),
            None,
            "the password itself is never given over http"
        );
        assert_eq!(
            answer_ahead("http://basic.test", "me", "word", "GET", "/", false),
            None
        );
        assert!(answer_asked("https://basic.test", &basic, "me", "word", "GET", "/").is_some());
        assert!(answer_ahead("https://basic.test", "me", "word", "GET", "/", true).is_some());
        // Another name, another server: nothing to answer ahead with.
        assert_eq!(
            answer_ahead("https://basic.test", "you", "word", "GET", "/", true),
            None
        );
        assert_eq!(
            answer_ahead("https://other.test", "me", "word", "GET", "/", true),
            None
        );
    }
    fn asked(server: &str, challenge: &str, password: &str) -> Option<String> {
        answer_asked(server, &[challenge.to_string()], "me", password, "GET", "/")
    }

    /// A name and password that were refused are kept from the server for a while:
    /// neither ahead nor when it asks again. A new password, or the listener trying
    /// anew, is not held back.
    #[test]
    fn what_a_server_refused_is_not_given_again() {
        let server = "https://refusing.test";
        let digest = r#"Digest realm="x", qop="auth", nonce="n1""#;
        assert!(asked(server, digest, "wrong").is_some());
        note_refused(server, "/", &[digest.to_string()], "me", "wrong");
        assert_eq!(asked(server, digest, "wrong"), None);
        assert_eq!(answer_ahead(server, "me", "wrong", "GET", "/", true), None);
        // Another password is another try; so is another name.
        assert!(asked(server, digest, "right").is_some());
        assert!(answer_asked(server, &[digest.to_string()], "you", "wrong", "GET", "/").is_some());
        // Refused again with the first one, then tried anew from the form.
        note_refused(server, "/", &[digest.to_string()], "me", "right");
        assert_eq!(asked(server, digest, "right"), None);
        try_anew(server, "me", "right");
        assert!(asked(server, digest, "right").is_some());
    }

    /// A server that has taken the answer in this run refuses one address, not the
    /// name: once, again after it took the answer once more, and as often as that
    /// one address is asked for (a song opened ahead and again at its turn). A second
    /// address in a row says the password was changed there, and the name and
    /// password are held back (a NAS would shut the device out after a few songs).
    /// One that says its question had grown old refuses nothing.
    #[test]
    fn a_refusal_counts_only_where_it_says_something_of_the_password() {
        let server = "https://accepting.test";
        let digest = r#"Digest realm="x", qop="auth", nonce="n1""#;
        let refuse = |path: &str| note_refused(server, path, &[digest.to_string()], "me", "word");
        assert!(asked(server, digest, "word").is_some());
        note_accepted(server, "me", "word");
        refuse("/music/a.flac");
        assert!(answer_ahead(server, "me", "word", "GET", "/", true).is_some());
        // (Asked anew, it is still the server that took the answer.)
        assert!(asked(server, digest, "word").is_some());
        note_accepted(server, "me", "word");
        refuse("/music/a.flac");
        refuse("/music/a.flac");
        refuse("/music/a.flac");
        assert!(
            asked(server, digest, "word").is_some(),
            "one address, however often"
        );
        // Another address refused with nothing taken since: the password is not right now.
        refuse("/music/b.flac");
        assert_eq!(asked(server, digest, "word"), None);
        assert_eq!(answer_ahead(server, "me", "word", "GET", "/", true), None);
        // The password typed again in the folder's form is tried again, and so is a
        // new one.
        try_anew(server, "me", "word");
        assert!(asked(server, digest, "word").is_some());
        assert!(asked(server, digest, "new word").is_some());

        let server = "https://stale.test";
        let stale = r#"Digest realm="x", qop="auth", nonce="n2", stale=true"#;
        assert!(asked(server, digest, "word").is_some());
        note_refused(server, "/", &[stale.to_string()], "me", "word");
        assert!(asked(server, stale, "word").is_some());
    }

    /// Two folders of one server under one name, one kept with the password as it
    /// is now and one with the password before it was changed there. The old one is
    /// refused and held back, and stays held back however often the right one is
    /// given and taken in between: each time it went out again would be one more
    /// failed sign-in, and a NAS shuts out the device that fails too often.
    #[test]
    fn another_password_of_the_same_name_does_not_bring_a_refused_one_back() {
        let server = "https://two-folders.test";
        let basic = r#"Basic realm="x""#;
        assert!(asked(server, basic, "right").is_some());
        note_accepted(server, "me", "right");
        note_refused(server, "/b/1", &[basic.to_string()], "me", "old");
        note_refused(server, "/b/2", &[basic.to_string()], "me", "old");
        for turn in 0..3 {
            assert_eq!(
                answer_ahead(server, "me", "old", "GET", "/b/3", true),
                None,
                "turn {turn}"
            );
            assert_eq!(asked(server, basic, "old"), None, "turn {turn}");
            // The other folder's songs go on being read with the right one.
            assert!(answer_ahead(server, "me", "right", "GET", "/a/1", true).is_some());
            note_accepted(server, "me", "right");
        }
    }

    /// What a server took is the password it was given, not the name. A password it
    /// never took is not right at its first refusal, though it has taken another of
    /// the same name (counted with that one, the refusal would pass for an address
    /// the name has no right to, and the old password would go out with the next
    /// song as well). The one it took keeps its standing: one address refused to it
    /// is still one address. And the listener trying one of them anew tries that
    /// one, not the other.
    #[test]
    fn what_a_server_makes_of_one_password_says_nothing_of_another() {
        let server = "https://one-name.test";
        let basic = r#"Basic realm="x""#;
        let challenges = [basic.to_string()];
        assert!(asked(server, basic, "right").is_some());
        note_accepted(server, "me", "right");
        // Answered ahead with the old password, the server asks the same again:
        // that is its no to a password it never took.
        assert!(refused_ahead(server, "me", "old", &challenges));
        assert!(!refused_ahead(server, "me", "right", &challenges));
        note_refused(server, "/b/1", &challenges, "me", "old");
        assert_eq!(answer_ahead(server, "me", "old", "GET", "/b/2", true), None);
        // One address refused to the password the server took: the address.
        note_refused(server, "/a/private/1", &challenges, "me", "right");
        assert!(answer_ahead(server, "me", "right", "GET", "/a/2", true).is_some());
        // The right one typed again in its folder's form does not try the old one.
        try_anew(server, "me", "right");
        note_accepted(server, "me", "right");
        assert_eq!(asked(server, basic, "old"), None);
        assert_eq!(answer_ahead(server, "me", "old", "GET", "/b/2", true), None);
        // The old one typed again in its own is tried once, and held back again.
        try_anew(server, "me", "old");
        assert!(asked(server, basic, "old").is_some());
        note_refused(server, "/b/", &challenges, "me", "old");
        assert_eq!(asked(server, basic, "old"), None);
        // (Another server, or another name, knows nothing of all this.)
        assert!(asked("https://other-name.test", basic, "old").is_some());
        assert!(answer_asked(server, &challenges, "you", "old", "GET", "/").is_some());
    }

    /// A password the server takes is not held back any longer. Two requests go out
    /// with it at the same time (a song that is read, a folder that is listed); one
    /// is refused, which holds the password back, and then the other is taken: the
    /// server's yes is the later word, and the password is given again. (It stayed
    /// held back for its ten minutes, taken or not.)
    #[test]
    fn a_password_the_server_takes_is_not_held_back_any_longer() {
        let server = "https://taking.test";
        let digest = r#"Digest realm="x", qop="auth", nonce="n1""#;
        assert!(asked(server, digest, "word").is_some());
        note_refused(server, "/music/a.flac", &[digest.to_string()], "me", "word");
        assert_eq!(asked(server, digest, "word"), None);
        note_accepted(server, "me", "word");
        assert!(asked(server, digest, "word").is_some());
        assert!(answer_ahead(server, "me", "word", "GET", "/", true).is_some());
        // And it stands as a password the server took: one address refused to it
        // is that address.
        note_refused(server, "/music/b.flac", &[digest.to_string()], "me", "word");
        assert!(asked(server, digest, "word").is_some());
    }

    /// A password is held back for a while, not for good: after it, it is tried
    /// once more.
    #[test]
    fn a_refused_password_is_held_back_for_a_while() {
        let since = Instant::now();
        let held = Standing {
            held_since: Some(since),
            ..Standing::default()
        };
        assert!(held.is_held_at(since));
        assert!(held.is_held_at(since + REFUSED_FOR - Duration::from_millis(1)));
        assert!(!held.is_held_at(since + REFUSED_FOR));
        assert!(!Standing::default().is_held_at(since));
    }

    /// Of how many names and passwords it is remembered what a server made of them
    /// is limited, and one that is held back is the last to be forgotten: forgotten,
    /// it would be given to the server again. What goes first is what says nothing
    /// any more, then the passwords a server took. Only when every one is held back
    /// does one of those go: the one held the longest.
    #[test]
    fn a_password_that_is_held_back_is_the_last_to_be_forgotten() {
        let of = |n: usize| account(&format!("https://nas-{n}.test"), "me", "word");
        let mut standing = HashMap::new();
        let refused = account("https://nas.test", "me", "wrong");
        standing_of(&mut standing, refused.clone()).held_since = Some(Instant::now());
        for n in 0..3 * MAX_REMEMBERED {
            standing_of(&mut standing, of(n)).accepted = n % 2 == 0;
            assert!(standing.len() <= MAX_REMEMBERED);
        }
        assert!(standing.get(&refused).is_some_and(Standing::is_held));
        // (The last one that was added is there: room was made for it.)
        assert!(standing.contains_key(&of(3 * MAX_REMEMBERED - 1)));

        let mut standing = HashMap::new();
        let first = Instant::now();
        for n in 0..MAX_REMEMBERED {
            standing_of(&mut standing, of(n)).held_since =
                Some(first + Duration::from_millis(n as u64));
        }
        standing_of(&mut standing, refused.clone()).held_since =
            Some(first + Duration::from_secs(1));
        assert_eq!(standing.len(), MAX_REMEMBERED);
        assert!(!standing.contains_key(&of(0)), "the one held the longest");
        assert!((1..MAX_REMEMBERED).all(|n| standing.contains_key(&of(n))));
        assert!(standing.contains_key(&refused));
    }

    /// Over a connection that is not TLS the password itself is never given: a
    /// server that takes nothing else is told apart, and one that offers Digest is
    /// answered with it.
    #[test]
    fn the_password_itself_never_goes_over_plain_http() {
        let digest = r#"Digest realm="nas", qop="auth", nonce="n1""#;
        let basic = r#"Basic realm="nas""#;
        let both = format!("{basic}, {digest}");
        assert!(wants_the_password_itself(&[basic.to_string()]));
        assert!(!wants_the_password_itself(&[digest.to_string()]));
        assert!(!wants_the_password_itself(std::slice::from_ref(&both)));
        assert!(!wants_the_password_itself(&["Negotiate".to_string()]));
        // A Digest that is not spoken here is no way out.
        let sess = r#"Basic realm="nas", Digest realm="nas", nonce="n", algorithm=MD5-sess"#;
        assert!(wants_the_password_itself(&[sess.to_string()]));

        let server = "http://plain-a.test";
        assert_eq!(asked(server, basic, "word"), None);
        assert!(asked(server, &both, "word").is_some_and(|answer| answer.starts_with("Digest ")));
        assert_eq!(
            answer_ahead(server, "me", "word", "GET", "/", false).map(|a| a.starts_with("Digest ")),
            Some(true)
        );
        // (Over TLS the certificate says who it is.)
        let server = "https://plain-a.test";
        assert!(asked(server, basic, "word").is_some_and(|answer| answer.starts_with("Basic ")));
        // An answer remembered for a TLS address is not given ahead over a connection
        // that is not.
        assert_eq!(answer_ahead(server, "me", "word", "GET", "/", false), None);
    }
}

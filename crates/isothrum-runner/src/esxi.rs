//! The ESXi host API client, the little of it the runner uses: signing in (`Login`, whose session
//! is a cookie), a VM's screen ticket (`AcquireTicket` of type `webmks`), which opens the VM's
//! console as a VNC websocket (`wss://<host>/ticket/<ticket>`) for one session, with no password
//! of its own, and the host's datastores (`RetrieveProperties`), the one VMs' disks go on picked
//! from them ([`roomiest`]). The host's certificate is checked as [`Trust`] says: by the system's trust store,
//! or, for a self-signed one, by its SHA-256 fingerprint alone ([`crate::tls`]); a certificate
//! refused ends the request before anything (the password) is sent.
//!
//! The API is SOAP (vSphere's `vim25`): the few requests are written here, and only the elements
//! asked for are read from the answers.

use std::fmt;
use std::time::Duration;

use crate::secrets::SecretValue;
use crate::tls::{Refusal, Tls, Trust};

/// How long one request may take, connecting included.
const REQUEST_LIMIT: Duration = Duration::from_secs(25);

/// The API version the requests speak: every ESXi from 6.5 answers it, and it has `webmks`
/// tickets.
const VERSION: &str = "urn:vim25/6.5";

/// The host's API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Api {
    /// `https://<host>[:<port>]`, without a path.
    pub(crate) base: String,
    /// How its certificate is trusted.
    pub(crate) trust: Trust,
}

/// A failed API request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The host refused the user and password.
    Refused,
    /// The host's certificate isn't the one pinned for it: nothing was sent.
    Untrusted(Refusal),
    /// Any other failure (the connection, the system's trust store refusing the certificate, a
    /// fault, an answer without what was asked): its reason.
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Refused => f.write_str("the host refused the user and password"),
            Failure::Untrusted(refusal) => refusal.fmt(f),
            Failure::Other(reason) => f.write_str(reason),
        }
    }
}

/// A VM's screen ticket: what opens its console's websocket, once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ticket {
    /// The ticket.
    pub(crate) ticket: SecretValue,
    /// The port its websocket answers on (the API's, 443, unless the host says another).
    pub(crate) port: u16,
}

impl Api {
    /// The API of host `host` (a host name or an address, a port allowed), its certificate
    /// trusted as `trust` says; none for a host that isn't one.
    pub(crate) fn at(host: &str, trust: Trust) -> Option<Api> {
        let (name, port) = host.rsplit_once(':').map_or((host, None), |(h, p)| (h, Some(p)));
        let fine = crate::graphical::native::host_name(name) && port.is_none_or(|p| p.parse::<u16>().is_ok());
        fine.then(|| Api {
            base: format!("https://{host}"),
            trust,
        })
    }

    /// The host, as a `wss://` URL names it, without its port.
    pub(crate) fn host(&self) -> &str {
        let server = self.base.strip_prefix("https://").unwrap_or(&self.base);
        server.rsplit_once(':').map_or(server, |(h, _)| h)
    }

    /// VM `vm_id`'s screen ticket, signed in as `user` with `password`: the session is logged out
    /// once the ticket is had (the ticket outlives it).
    pub(crate) async fn screen_ticket(&self, user: &str, password: &SecretValue, vm_id: &str) -> Result<Ticket, Failure> {
        let acquire = format!(
            r#"<AcquireTicket xmlns="urn:vim25"><_this type="VirtualMachine">{}</_this><ticketType>webmks</ticketType></AcquireTicket>"#,
            escaped(vm_id)
        );
        let session = self.sign_in(user, password).await?;
        let answer = session.call(&acquire).await;
        session.log_out().await;
        let body = answer?;
        let ticket = element(&body, "ticket").ok_or_else(|| Failure::Other("an `AcquireTicket` answer without its ticket".to_owned()))?;
        let port = match element(&body, "port") {
            Some(p) => p
                .parse()
                .map_err(|_| Failure::Other(format!("an `AcquireTicket` port `{}` that isn't one", p.escape_debug())))?,
            None => 443,
        };
        Ok(Ticket {
            ticket: SecretValue::new(ticket),
            port,
        })
    }

    /// The host's datastores, signed in as `user` with `password`: those its API lists (the
    /// system's own `OSDATA` volume isn't one), each with its kind and room.
    pub(crate) async fn datastores(&self, user: &str, password: &SecretValue) -> Result<Vec<Datastore>, Failure> {
        let session = self.sign_in(user, password).await?;
        let read = session.datastores().await;
        session.log_out().await;
        read
    }

    /// A session signed in as `user` with `password`.
    async fn sign_in(&self, user: &str, password: &SecretValue) -> Result<Session<'_>, Failure> {
        let tls = Tls::new(self.trust).map_err(|e| Failure::Other(e.to_string()))?;
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls.config().clone())
            .connect_timeout(REQUEST_LIMIT)
            .timeout(REQUEST_LIMIT)
            .build()
            .map_err(|e| Failure::Other(format!("no HTTP client: {}", chain(&e))))?;
        let client = Client { api: self, http, tls };
        let login = format!(
            r#"<Login xmlns="urn:vim25"><_this type="SessionManager">ha-sessionmgr</_this><userName>{}</userName><password>{}</password></Login>"#,
            escaped(user),
            escaped(password.expose())
        );
        let (cookie, _) = client.call(&login, None).await?;
        let cookie = cookie.ok_or_else(|| Failure::Other("a sign-in answered with no session".to_owned()))?;
        Ok(Session { client, cookie })
    }
}

/// A signed-in session of the host's API.
struct Session<'a> {
    client: Client<'a>,
    /// Its cookie.
    cookie: SecretValue,
}

impl Session<'_> {
    /// The body of the answer to request `body`.
    async fn call(&self, body: &str) -> Result<String, Failure> {
        self.client.call(body, Some(&self.cookie)).await.map(|(_, text)| text)
    }

    /// The host's datastores, as [`Api::datastores`] says.
    async fn datastores(&self) -> Result<Vec<Datastore>, Failure> {
        let listed = self.call(&properties("HostSystem", &["ha-host"], &["datastore"])).await?;
        let ids = values(&listed, "ManagedObjectReference");
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let fields = ["summary.name", "summary.type", "summary.freeSpace", "summary.accessible"];
        let read = self.call(&properties("Datastore", &ids, &fields)).await?;
        Ok(blocks(&read, "returnval").iter().filter_map(|r| Datastore::read(r)).collect())
    }

    /// Ends the session, its failure not the caller's: what it gave outlives it.
    async fn log_out(self) {
        let logout = r#"<Logout xmlns="urn:vim25"><_this type="SessionManager">ha-sessionmgr</_this></Logout>"#;
        if let Err(e) = self.call(logout).await {
            tracing::debug!(error = %e, "the ESXi session wasn't logged out");
        }
    }
}

/// A datastore of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Datastore {
    /// Its name, as `esxi_disk_store` takes it.
    pub(crate) name: String,
    /// Its file system: `VMFS`, `NFS`, `NFS41`, `vsan`, `VVOL`...
    pub(crate) kind: String,
    /// Its free room, in bytes.
    pub(crate) free: u64,
    /// Whether the host reaches it now.
    pub(crate) accessible: bool,
}

impl Datastore {
    /// One `returnval` of a `RetrieveProperties` answer for a datastore's summary fields; none
    /// when it lacks its name or room.
    fn read(returned: &str) -> Option<Datastore> {
        let field = |name: &str| {
            blocks(returned, "propSet")
                .into_iter()
                .find(|p| element(p, "name").as_deref() == Some(name))
                .and_then(|p| element(&p, "val"))
        };
        Some(Datastore {
            name: field("summary.name")?,
            kind: field("summary.type").unwrap_or_default(),
            free: field("summary.freeSpace")?.parse().ok()?,
            accessible: field("summary.accessible").is_none_or(|a| a == "true"),
        })
    }
}

/// The file systems a VM's disks may go on.
const DISK_KINDS: [&str; 5] = ["VMFS", "NFS", "NFS41", "vsan", "VVOL"];

/// The datastore a VM's disks go on when the run names none: of those the host reaches, on a file
/// system that holds VMs' disks, the one with the most room.
pub(crate) fn roomiest(stores: &[Datastore]) -> Option<&Datastore> {
    stores
        .iter()
        .filter(|d| d.accessible && DISK_KINDS.iter().any(|k| k.eq_ignore_ascii_case(&d.kind)))
        .max_by_key(|d| d.free)
}

/// A `RetrieveProperties` request: properties `fields` of the objects `ids` of type `kind`.
fn properties(kind: &str, ids: &[&str], fields: &[&str]) -> String {
    let mut paths = String::new();
    for field in fields {
        paths.push_str("<pathSet>");
        paths.push_str(&escaped(field));
        paths.push_str("</pathSet>");
    }
    let mut objects = String::new();
    for id in ids {
        objects.push_str(r#"<objectSet><obj type=""#);
        objects.push_str(kind);
        objects.push_str(r#"">"#);
        objects.push_str(&escaped(id));
        objects.push_str("</obj></objectSet>");
    }
    format!(
        r#"<RetrieveProperties xmlns="urn:vim25"><_this type="PropertyCollector">ha-property-collector</_this><specSet><propSet><type>{kind}</type>{paths}</propSet>{objects}</specSet></RetrieveProperties>"#
    )
}

/// An HTTP client for one host's requests, and the certificate it was last offered.
struct Client<'a> {
    api: &'a Api,
    http: reqwest::Client,
    tls: Tls,
}

impl Client<'_> {
    /// The answer to SOAP request `body` (signed in with session `cookie`): the session cookie it
    /// sets, if any, and its body.
    async fn call(&self, body: &str, cookie: Option<&SecretValue>) -> Result<(Option<SecretValue>, String), Failure> {
        let envelope = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/"><soapenv:Body>{body}</soapenv:Body></soapenv:Envelope>"#
        );
        let mut request = self
            .http
            .post(format!("{}/sdk", self.api.base))
            .header("Content-Type", "text/xml; charset=utf-8")
            .header("SOAPAction", VERSION)
            .body(envelope);
        if let Some(cookie) = cookie {
            request = request.header("Cookie", cookie.expose());
        }
        let answer = match request.send().await {
            Ok(answer) => answer,
            Err(e) => return Err(self.tls.refused().map_or_else(|| sending(&chain(&e)), Failure::Untrusted)),
        };
        let status = answer.status().as_u16();
        let session = answer
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|v| v.split(';').next().filter(|c| c.trim_start().starts_with("vmware_soap_session=")))
            .map(|c| SecretValue::new(c.trim()));
        let text = answer
            .text()
            .await
            .map_err(|e| Failure::Other(format!("the answer couldn't be read: {}", chain(&e))))?;
        answered(status, &text).map(|()| (session, text))
    }
}

/// A request that failed for `reason`: a certificate this computer's trust store refused said so,
/// with how a self-signed one is trusted instead.
fn sending(reason: &str) -> Failure {
    if reason.contains("invalid peer certificate") {
        return Failure::Other(format!(
            "this computer doesn't trust the host's certificate ({reason}): a self-signed one is trusted by its SHA-256 fingerprint, given as `ESXI_TLS_FINGERPRINT`"
        ));
    }
    Failure::Other(reason.to_owned())
}

/// Whether an answer of HTTP `status` with `body` is one, its fault told otherwise: a refused
/// sign-in apart.
fn answered(status: u16, body: &str) -> Result<(), Failure> {
    if status < 400 {
        return Ok(());
    }
    if body.contains("InvalidLogin") {
        return Err(Failure::Refused);
    }
    let fault = element(body, "faultstring").unwrap_or_else(|| format!("HTTP {status}"));
    Err(Failure::Other(format!("the host's API answered: {fault}")))
}

/// The text of the first element named `name` (any namespace prefix) in `xml`, its entities
/// read; none when it has none.
fn element(xml: &str, name: &str) -> Option<String> {
    let mut rest = xml;
    while let Some((_, after)) = rest.split_once('<') {
        let (tag, inner) = after.split_once('>')?;
        rest = inner;
        let local = tag.split_whitespace().next()?.rsplit(':').next()?;
        if local == name && !tag.starts_with('/') && !tag.ends_with('/') {
            let (text, _) = inner.split_once("</")?;
            return Some(unescaped(text));
        }
    }
    None
}

/// The raw inner XML of each element named `name` (any namespace prefix, not nested in another
/// of its name) in `xml`.
fn blocks(xml: &str, name: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some((_, after)) = rest.split_once('<') {
        let Some((tag, inner)) = after.split_once('>') else { break };
        rest = inner;
        let local = tag.split_whitespace().next().and_then(|t| t.rsplit(':').next());
        if local != Some(name) || tag.starts_with('/') || tag.ends_with('/') {
            continue;
        }
        let prefix = tag.split_whitespace().next().unwrap_or_default();
        let Some((body, after_close)) = inner.split_once(&format!("</{prefix}>")) else {
            break;
        };
        found.push(body.to_owned());
        rest = after_close;
    }
    found
}

/// The text of each element named `name` (any namespace prefix) in `xml`, its entities read.
fn values(xml: &str, name: &str) -> Vec<String> {
    blocks(xml, name).iter().map(|b| unescaped(b)).collect()
}

/// `text` with XML's special characters written as entities.
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `text` with XML's predefined entities read.
fn unescaped(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// An error with its causes, on one line.
fn chain(e: &dyn std::error::Error) -> String {
    std::iter::successors(Some(e), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// A host answering as ESXi's API does, for other modules' tests.
#[cfg(test)]
pub(crate) mod fake {
    /// The answer of a host with datastores `datastore1` (VMFS, 30 GiB free), `big-nfs` (NFS,
    /// 90 GiB free, out of reach) and `fast` (VMFS, 60 GiB free), signed in to as `root`.
    pub(crate) fn host(r: &crate::testing::https::Request) -> (u16, Vec<(String, String)>, String) {
        let ok = |body: &str| format!("<soapenv:Envelope><soapenv:Body>{body}</soapenv:Body></soapenv:Envelope>");
        if r.body.contains("<Login ") {
            assert!(r.body.contains("<userName>root</userName>"), "{}", r.body);
            let cookie = ("Set-Cookie".to_owned(), "vmware_soap_session=\"s1\"; Path=/; HttpOnly".to_owned());
            return (200, vec![cookie], ok("<LoginResponse><returnval><key>k</key></returnval></LoginResponse>"));
        }
        assert_eq!(r.header("cookie"), Some("vmware_soap_session=\"s1\""), "signed in");
        if r.body.contains("<obj type=\"HostSystem\">ha-host</obj>") {
            let refs = ["datastore-1", "datastore-2", "datastore-3"]
                .map(|d| format!(r#"<ManagedObjectReference type="Datastore" xsi:type="ManagedObjectReference">{d}</ManagedObjectReference>"#))
                .concat();
            return (
                200,
                Vec::new(),
                ok(&format!(
                    r#"<RetrievePropertiesResponse><returnval><obj type="HostSystem">ha-host</obj><propSet><name>datastore</name><val xsi:type="ArrayOfManagedObjectReference">{refs}</val></propSet></returnval></RetrievePropertiesResponse>"#
                )),
            );
        }
        if r.body.contains("<type>Datastore</type>") {
            let store = |id: &str, name: &str, kind: &str, gib: u64, accessible: bool| {
                let prop = |n: &str, v: &str| format!("<propSet><name>{n}</name><val>{v}</val></propSet>");
                format!(
                    r#"<returnval><obj type="Datastore">{id}</obj>{}{}{}{}</returnval>"#,
                    prop("summary.accessible", &accessible.to_string()),
                    prop("summary.freeSpace", &(gib << 30).to_string()),
                    prop("summary.name", name),
                    prop("summary.type", kind)
                )
            };
            let body = [
                store("datastore-1", "datastore1", "VMFS", 30, true),
                store("datastore-2", "big-nfs", "NFS", 90, false),
                store("datastore-3", "fast", "VMFS", 60, true),
            ]
            .concat();
            return (200, Vec::new(), ok(&format!("<RetrievePropertiesResponse>{body}</RetrievePropertiesResponse>")));
        }
        assert!(r.body.contains("<Logout "), "{}", r.body);
        (200, Vec::new(), ok("<LogoutResponse/>"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::https::{Server, fingerprint};
    use crate::tls::Fingerprint;

    /// The host's answer to `request`: a session cookie for a sign-in, a ticket for the VM asked.
    fn host(r: &crate::testing::https::Request) -> (u16, Vec<(String, String)>, String) {
        let ok = |body: &str| format!("<soapenv:Envelope><soapenv:Body>{body}</soapenv:Body></soapenv:Envelope>");
        if r.body.contains("<Login ") {
            assert!(r.body.contains("<userName>root</userName><password>p&amp;&lt;ss</password>"), "{}", r.body);
            let cookie = ("Set-Cookie".to_owned(), "vmware_soap_session=\"s1\"; Path=/; HttpOnly".to_owned());
            return (200, vec![cookie], ok("<LoginResponse><returnval><key>k</key></returnval></LoginResponse>"));
        }
        assert_eq!(r.header("cookie"), Some("vmware_soap_session=\"s1\""), "signed in");
        if r.body.contains("<AcquireTicket ") {
            assert!(
                r.body.contains(r#"<_this type="VirtualMachine">15</_this><ticketType>webmks</ticketType>"#),
                "{}",
                r.body
            );
            let ticket = "<AcquireTicketResponse><returnval><ticket>abc&amp;1</ticket><cfgFile>x</cfgFile><host>esxi</host><port>443</port></returnval></AcquireTicketResponse>";
            return (200, Vec::new(), ok(ticket));
        }
        assert!(r.body.contains("<Logout "), "{}", r.body);
        (200, Vec::new(), ok("<LogoutResponse/>"))
    }

    #[tokio::test]
    async fn a_ticket_is_asked_signed_in_and_the_session_logged_out() {
        let server = Server::start_with_headers(host).await.unwrap();
        let at = server.endpoint.trim_start_matches("https://");
        let api = Api::at(at, Trust::Pinned(Some(fingerprint()))).unwrap();
        let ticket = api.screen_ticket("root", &SecretValue::new("p&<ss"), "15").await.unwrap();
        assert_eq!((ticket.ticket.expose(), ticket.port), ("abc&1", 443));
        let calls: Vec<String> = server
            .requests()
            .iter()
            .map(|r| r.header("soapaction").unwrap_or_default().to_owned())
            .collect();
        assert_eq!(calls, [VERSION; 3]);
        assert_eq!(api.host(), "127.0.0.1");
    }

    #[tokio::test]
    async fn a_certificate_not_pinned_is_refused_before_the_password_is_sent() {
        let server = Server::start_with_headers(host).await.unwrap();
        let api = Api::at(server.endpoint.trim_start_matches("https://"), Trust::Pinned(Some(Fingerprint::of(b"another")))).unwrap();
        let refused = api.screen_ticket("root", &SecretValue::new("p&<ss"), "15").await.unwrap_err();
        assert!(matches!(refused, Failure::Untrusted(_)), "{refused:?}");
        assert!(server.requests().is_empty(), "nothing reached the host");
    }

    #[tokio::test]
    async fn a_self_signed_certificate_the_system_refuses_says_how_to_pin_it() {
        let server = Server::start_with_headers(host).await.unwrap();
        let api = Api::at(server.endpoint.trim_start_matches("https://"), Trust::System).unwrap();
        let refused = api.screen_ticket("root", &SecretValue::new("p&<ss"), "15").await.unwrap_err();
        assert!(refused.to_string().contains("`ESXI_TLS_FINGERPRINT`"), "{refused}");
        assert!(server.requests().is_empty(), "nothing reached the host");
    }

    #[tokio::test]
    async fn the_datastores_are_read_signed_in_and_the_roomiest_in_reach_is_picked() {
        let server = Server::start_with_headers(super::fake::host).await.unwrap();
        let api = Api::at(server.endpoint.trim_start_matches("https://"), Trust::Pinned(Some(fingerprint()))).unwrap();
        let stores = api.datastores("root", &SecretValue::new("pw")).await.unwrap();
        let names: Vec<&str> = stores.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["datastore1", "big-nfs", "fast"]);
        assert_eq!(
            stores[1],
            Datastore {
                name: "big-nfs".into(),
                kind: "NFS".into(),
                free: 90 << 30,
                accessible: false
            }
        );
        assert_eq!(roomiest(&stores).map(|d| d.name.as_str()), Some("fast"), "the NFS one is out of reach");
        let asked: Vec<bool> = server.requests().iter().map(|r| r.body.contains("<Logout ")).collect();
        assert_eq!(asked, [false, false, false, true], "signed in, two reads, logged out");
    }

    #[test]
    fn only_a_file_system_for_vms_disks_is_picked() {
        let store = |name: &str, kind: &str, free: u64| Datastore {
            name: name.into(),
            kind: kind.into(),
            free,
            accessible: true,
        };
        let stores = [
            store("OSDATA", "VMFS-L", 900),
            store("tools", "OTHER", 800),
            store("nfs", "nfs41", 20),
            store("ds", "VMFS", 10),
        ];
        assert_eq!(roomiest(&stores).map(|d| d.name.as_str()), Some("nfs"));
        assert_eq!(roomiest(&stores[..2]), None);
        assert_eq!(roomiest(&[]), None);
    }

    #[test]
    fn blocks_are_read_whole_by_their_local_name() {
        let xml = "<r><returnval><propSet><name>a</name></propSet></returnval><x:returnval>b&amp;</x:returnval><returnval/></r>";
        assert_eq!(blocks(xml, "returnval"), ["<propSet><name>a</name></propSet>", "b&amp;"]);
        assert_eq!(values(xml, "returnval")[1], "b&");
        assert_eq!(blocks(xml, "missing"), Vec::<String>::new());
    }

    #[test]
    fn a_refused_sign_in_and_another_fault_are_told_apart() {
        let invalid = "<soapenv:Fault><faultcode>ServerFaultCode</faultcode><faultstring>Cannot complete login due to an incorrect user name or password.</faultstring><detail><InvalidLoginFault xmlns=\"urn:vim25\"/></detail></soapenv:Fault>";
        assert_eq!(answered(500, invalid), Err(Failure::Refused));
        let other = "<soapenv:Fault><faultstring>The object &apos;vim.VirtualMachine:99&apos; has already been deleted</faultstring></soapenv:Fault>";
        assert_eq!(
            answered(500, other),
            Err(Failure::Other(
                "the host's API answered: The object 'vim.VirtualMachine:99' has already been deleted".to_owned()
            ))
        );
        assert_eq!(answered(200, ""), Ok(()));
    }

    #[test]
    fn a_host_is_a_name_or_an_address_with_its_port() {
        let base = |h: &str| Api::at(h, Trust::System).map(|a| a.base);
        assert_eq!(base("esxi.example").as_deref(), Some("https://esxi.example"));
        assert_eq!(base("10.0.0.5:8443").as_deref(), Some("https://10.0.0.5:8443"));
        for bad in ["https://esxi", "esxi/x", "root@esxi", "esxi:x", ""] {
            assert_eq!(base(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_element_is_read_by_its_local_name() {
        let xml = r#"<a:x><b:ticket attr="1">t&lt;1</b:ticket><port>8443</port><empty/></a:x>"#;
        assert_eq!(element(xml, "ticket").as_deref(), Some("t<1"));
        assert_eq!(element(xml, "port").as_deref(), Some("8443"));
        assert_eq!(element(xml, "empty"), None);
        assert_eq!(element(xml, "host"), None);
    }
}

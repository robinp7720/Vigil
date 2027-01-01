//! Wi-Fi networks and VPNs on the Network page. The list is rebuilt whenever
//! the state changes; the sign-in form lives outside it, so results of a scan
//! cannot interrupt typing.

use std::path::PathBuf;
use std::rc::Weak;

use super::*;
use crate::{
    EapMethod, EapTunnel, EnterpriseCredentials, NetworkOperation, Secret, ServerCheck, VpnState,
    WifiCredentials, WifiNetworkState, WifiSecurity,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetworkManagerSpec {
    pub wifi_available: bool,
    pub wifi_enabled: bool,
    pub scanning: bool,
    pub attempts: u64,
    pub networks: Vec<WifiNetworkState>,
    pub vpns: Vec<VpnState>,
    pub error: Option<String>,
}

pub(super) fn network_manager_spec(network: &crate::NetworkState) -> NetworkManagerSpec {
    NetworkManagerSpec {
        wifi_available: network.wifi_available,
        wifi_enabled: network.wifi_enabled.unwrap_or(false),
        scanning: network.scanning,
        attempts: network.wifi_attempts,
        networks: network.networks.clone(),
        vpns: network.vpns.clone(),
        error: network.error.clone(),
    }
}

pub(super) fn network_detail(network: &WifiNetworkState) -> String {
    match network.operation {
        Some(NetworkOperation::Connecting) => return "Connecting…".to_string(),
        Some(NetworkOperation::Disconnecting) => return "Disconnecting…".to_string(),
        None => {}
    }
    if let Some(error) = &network.error {
        return error.clone();
    }
    let security = match network.security {
        WifiSecurity::Open => "Not encrypted",
        WifiSecurity::Enhanced => "No password",
        WifiSecurity::Personal => "Password required",
        WifiSecurity::Enterprise => "Enterprise sign-in",
        WifiSecurity::Legacy => "Outdated WEP security",
    };
    match (&network.saved, network.signal) {
        _ if network.connected && network.security == WifiSecurity::Open => {
            "Connected · Not encrypted".to_string()
        }
        _ if network.connected => "Connected".to_string(),
        (Some(_), None) => "Out of range".to_string(),
        (Some(saved), _) if !saved.autoconnect => "Saved · Connects manually".to_string(),
        (Some(_), _) => "Saved".to_string(),
        (None, _) => security.to_string(),
    }
}

fn signal_icon(signal: Option<u8>) -> &'static str {
    match signal {
        Some(4..) => "network-wireless-signal-excellent-symbolic",
        Some(3) => "network-wireless-signal-good-symbolic",
        Some(2) => "network-wireless-signal-ok-symbolic",
        Some(1) => "network-wireless-signal-weak-symbolic",
        Some(0) => "network-wireless-signal-none-symbolic",
        None => "network-wireless-offline-symbolic",
    }
}

fn signal_text(signal: Option<u8>) -> &'static str {
    match signal {
        Some(3..) => "strong signal",
        Some(2) => "fair signal",
        Some(_) => "weak signal",
        None => "out of range",
    }
}

/// What selecting a network does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrimaryAction {
    Options,
    Connect,
    Join,
    SignIn,
    Editor,
}

pub(super) fn primary_action(network: &WifiNetworkState) -> PrimaryAction {
    match (&network.saved, network.security) {
        // Show the options first: one stray click should not cut the connection.
        _ if network.connected => PrimaryAction::Options,
        (Some(_), _) if network.signal.is_none() => PrimaryAction::Options,
        (Some(saved), _) if network.needs_password && saved.password_editable => {
            PrimaryAction::SignIn
        }
        (Some(_), _) => PrimaryAction::Connect,
        (None, WifiSecurity::Open | WifiSecurity::Enhanced) => PrimaryAction::Join,
        (None, WifiSecurity::Personal | WifiSecurity::Enterprise) => PrimaryAction::SignIn,
        (None, WifiSecurity::Legacy) => PrimaryAction::Editor,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LoginMethod {
    #[default]
    Peap,
    Ttls,
    Pwd,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LoginCheck {
    #[default]
    System,
    File,
    None,
}

/// The form's contents before they are checked.
#[derive(Clone, Default)]
pub(super) struct SignIn {
    pub identity: String,
    pub password: String,
    pub method: LoginMethod,
    pub pap: bool,
    pub anonymous: String,
    pub check: LoginCheck,
    pub domain: String,
    pub certificate: String,
}

fn filled(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

impl SignIn {
    /// `None` while something required is missing. Certificate files are only
    /// checked for a full path here; NetworkManager reads them as root.
    pub fn credentials(&self, security: WifiSecurity, replace: bool) -> Option<WifiCredentials> {
        if self.password.is_empty() {
            return None;
        }
        let password = Secret::new(self.password.as_str());
        if replace || security == WifiSecurity::Personal {
            let fits = security != WifiSecurity::Personal || self.password.len() >= 8;
            return fits.then_some(WifiCredentials::Password(password));
        }
        if security != WifiSecurity::Enterprise {
            return None;
        }
        let tunnel = || {
            let server = match self.check {
                LoginCheck::System => ServerCheck::SystemAuthorities {
                    domain: filled(&self.domain)?,
                },
                LoginCheck::File => ServerCheck::Certificate {
                    path: certificate_path(&self.certificate)?,
                    domain: filled(&self.domain),
                },
                LoginCheck::None => ServerCheck::Unverified,
            };
            Some(EapTunnel {
                anonymous_identity: filled(&self.anonymous),
                server,
            })
        };
        Some(WifiCredentials::Enterprise(EnterpriseCredentials {
            method: match self.method {
                LoginMethod::Peap => EapMethod::Peap(tunnel()?),
                LoginMethod::Ttls => EapMethod::Ttls {
                    tunnel: tunnel()?,
                    pap: self.pap,
                },
                LoginMethod::Pwd => EapMethod::Pwd,
            },
            identity: filled(&self.identity)?,
            password,
        }))
    }
}

fn certificate_path(text: &str) -> Option<PathBuf> {
    let text = filled(text)?;
    let path = match text.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()?.join(rest),
        None => PathBuf::from(text),
    };
    path.is_absolute().then_some(path)
}

/// A row of mutually exclusive buttons. Popups would need their own surface
/// above the panel, and every choice here has three options at most.
struct Choice {
    root: gtk::Box,
    buttons: Vec<gtk::ToggleButton>,
}

impl Choice {
    fn new(title: &str, options: &[&str]) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.append(&section_eyebrow(title));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        row.set_homogeneous(true);
        let mut buttons = Vec::<gtk::ToggleButton>::new();
        for option in options {
            let button = gtk::ToggleButton::with_label(option);
            button.add_css_class("compact-action");
            button.add_css_class("network-choice");
            button.update_property(&[gtk::accessible::Property::Label(&format!(
                "{title}: {option}"
            ))]);
            button.set_group(buttons.first());
            row.append(&button);
            buttons.push(button);
        }
        buttons[0].set_active(true);
        root.append(&row);
        Self { root, buttons }
    }

    fn selected(&self) -> usize {
        self.buttons
            .iter()
            .position(|button| button.is_active())
            .unwrap_or_default()
    }
}

struct FormTarget {
    id: String,
    security: WifiSecurity,
    /// A new password for a saved network instead of a first sign-in.
    replace: bool,
    /// The attempt count when the form was sent.
    sent: Option<u64>,
}

struct SignInForm {
    root: gtk::Box,
    title: gtk::Label,
    instruction: gtk::Label,
    fields: gtk::Box,
    enterprise: gtk::Box,
    tunnel: gtk::Box,
    identity: gtk::Entry,
    password: gtk::PasswordEntry,
    method: Choice,
    inner: Choice,
    anonymous: gtk::Entry,
    check: Choice,
    certificate: gtk::Entry,
    domain: gtk::Entry,
    warning: gtk::Label,
    error: gtk::Label,
    spinner: gtk::Spinner,
    cancel: gtk::Button,
    submit: gtk::Button,
    target: RefCell<Option<FormTarget>>,
}

fn form_entry(placeholder: &str) -> gtk::Entry {
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some(placeholder));
    entry.update_property(&[gtk::accessible::Property::Label(placeholder)]);
    entry
}

fn form_text(class: &str) -> gtk::Label {
    let label = gtk::Label::new(None);
    label.add_css_class(class);
    label.set_wrap(true);
    label.set_xalign(0.0);
    label
}

impl SignInForm {
    fn new() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
        root.add_css_class("bluetooth-pairing-card");
        root.add_css_class("network-form");
        root.set_visible(false);
        let title = form_text("bluetooth-pairing-title");
        let instruction = form_text("supporting-text");

        let identity = form_entry("Username");
        let password = gtk::PasswordEntry::new();
        password.set_show_peek_icon(true);
        password.set_placeholder_text(Some("Password"));
        password.update_property(&[gtk::accessible::Property::Label("Password")]);

        let method = Choice::new("Method", &["PEAP", "TTLS", "PWD"]);
        let inner = Choice::new("Inner sign-in", &["MSCHAPv2", "PAP"]);
        let anonymous = form_entry("Anonymous identity (optional)");
        let check = Choice::new(
            "Server certificate",
            &["System", "From file", "Do not check"],
        );
        let certificate = form_entry("Path to the CA certificate");
        let domain = form_entry("Server name");
        let warning = form_text("network-warning");
        warning.set_label("Anyone imitating this network can capture your sign-in details.");
        let tunnel = gtk::Box::new(gtk::Orientation::Vertical, 8);
        tunnel.append(&inner.root);
        tunnel.append(&anonymous);
        tunnel.append(&check.root);
        tunnel.append(&certificate);
        tunnel.append(&domain);
        tunnel.append(&warning);
        let enterprise = gtk::Box::new(gtk::Orientation::Vertical, 8);
        enterprise.append(&method.root);
        enterprise.append(&tunnel);

        let fields = gtk::Box::new(gtk::Orientation::Vertical, 8);
        fields.append(&identity);
        fields.append(&password);
        fields.append(&enterprise);

        let error = form_text("bluetooth-error");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spinner = gtk::Spinner::new();
        spinner.set_hexpand(true);
        spinner.set_halign(gtk::Align::Start);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("compact-action");
        let submit = gtk::Button::with_label("Connect");
        submit.add_css_class("primary-action");
        actions.append(&spinner);
        actions.append(&cancel);
        actions.append(&submit);

        for child in [&title, &instruction] {
            root.append(child);
        }
        root.append(&fields);
        root.append(&error);
        root.append(&actions);
        Self {
            root,
            title,
            instruction,
            fields,
            enterprise,
            tunnel,
            identity,
            password,
            method,
            inner,
            anonymous,
            check,
            certificate,
            domain,
            warning,
            error,
            spinner,
            cancel,
            submit,
            target: RefCell::new(None),
        }
    }

    fn contents(&self) -> SignIn {
        SignIn {
            identity: self.identity.text().into(),
            password: self.password.text().into(),
            method: [LoginMethod::Peap, LoginMethod::Ttls, LoginMethod::Pwd]
                [self.method.selected()],
            pap: self.inner.selected() == 1,
            anonymous: self.anonymous.text().into(),
            check: [LoginCheck::System, LoginCheck::File, LoginCheck::None][self.check.selected()],
            domain: self.domain.text().into(),
            certificate: self.certificate.text().into(),
        }
    }

    fn credentials(&self) -> Option<WifiCredentials> {
        let target = self.target.borrow();
        let target = target.as_ref()?;
        self.contents().credentials(target.security, target.replace)
    }

    /// Show the fields the current choices need.
    fn sync(&self) {
        let Some((full, busy)) = self.target.borrow().as_ref().map(|target| {
            (
                target.security == WifiSecurity::Enterprise && !target.replace,
                target.sent.is_some(),
            )
        }) else {
            return;
        };
        let contents = self.contents();
        self.identity.set_visible(full);
        self.enterprise.set_visible(full);
        self.tunnel.set_visible(contents.method != LoginMethod::Pwd);
        self.inner
            .root
            .set_visible(contents.method == LoginMethod::Ttls);
        self.certificate
            .set_visible(contents.check == LoginCheck::File);
        self.domain.set_visible(contents.check != LoginCheck::None);
        self.domain
            .set_placeholder_text(Some(if contents.check == LoginCheck::File {
                "Server name (optional)"
            } else {
                "Server name, such as radius.example.org"
            }));
        self.warning.set_visible(contents.check == LoginCheck::None);
        self.fields.set_sensitive(!busy);
        self.spinner.set_spinning(busy);
        self.submit
            .set_label(if busy { "Connecting…" } else { "Connect" });
        self.submit
            .set_sensitive(!busy && self.credentials().is_some());
    }

    fn open(&self, network: &WifiNetworkState) {
        self.clear();
        let replace = network.saved.is_some();
        *self.target.borrow_mut() = Some(FormTarget {
            id: network.id.clone(),
            security: network.security,
            replace,
            sent: None,
        });
        self.title.set_label(&network.ssid);
        self.instruction
            .set_label(match (network.security, replace) {
                (_, true) => "Enter the new password for this saved network.",
                (WifiSecurity::Enterprise, _) => {
                    "Use the sign-in details and server settings from your organization."
                }
                _ => "Enter the network password.",
            });
        self.show_error(network.error.as_deref());
        self.sync();
        self.root.set_visible(true);
        if gtk::prelude::WidgetExt::is_visible(&self.identity) {
            self.identity.grab_focus();
        } else {
            self.password.grab_focus();
        }
    }

    fn show_error(&self, error: Option<&str>) {
        self.error.set_label(error.unwrap_or_default());
        self.error.set_visible(error.is_some());
    }

    fn clear(&self) {
        *self.target.borrow_mut() = None;
        for entry in [
            &self.identity,
            &self.anonymous,
            &self.certificate,
            &self.domain,
        ] {
            entry.set_text("");
        }
        self.password.set_text("");
        for choice in [&self.method, &self.inner, &self.check] {
            choice.buttons[0].set_active(true);
        }
        self.show_error(None);
        self.spinner.stop();
    }

    fn close(&self) {
        self.clear();
        self.root.set_visible(false);
    }

    fn is_open(&self) -> bool {
        self.target.borrow().is_some()
    }

    /// Apply the outcome of a sent form: close on success, keep the entered
    /// details for another try otherwise.
    fn update(&self, spec: &NetworkManagerSpec) {
        if !self.is_open() {
            return;
        }
        if !spec.wifi_enabled {
            self.close();
            return;
        }
        let error = {
            let mut target = self.target.borrow_mut();
            let Some(target) = target.as_mut() else {
                return;
            };
            if target.sent.is_none_or(|sent| sent == spec.attempts) {
                return;
            }
            target.sent = None;
            spec.networks
                .iter()
                .find(|network| network.id == target.id)
                .and_then(|network| network.error.clone())
        };
        match error {
            Some(error) => {
                self.show_error(Some(&error));
                self.sync();
                self.password.grab_focus();
            }
            None => self.close(),
        }
    }
}

#[derive(Default)]
struct Options {
    uuid: Option<String>,
    confirming: bool,
}

pub(super) struct WifiSection {
    pub(super) root: gtk::Box,
    list: gtk::Box,
    form: SignInForm,
    sender: Sender<ActionRequest>,
    /// Starts the network editor; `None` when it is not installed.
    editor: Option<Rc<dyn Fn()>>,
    options: RefCell<Options>,
    spec: RefCell<NetworkManagerSpec>,
    visible: Cell<bool>,
    scanning: Cell<bool>,
    this: Weak<Self>,
}

impl WifiSection {
    pub(super) fn new(sender: Sender<ActionRequest>, editor: Option<Rc<dyn Fn()>>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 7);
        list.add_css_class("bluetooth-device-list");
        let form = SignInForm::new();
        root.append(&form.root);
        root.append(&list);
        if let Some(editor) = editor.clone() {
            let button = gtk::Button::with_label("Advanced network settings…");
            button.add_css_class("compact-action");
            button.set_halign(gtk::Align::Start);
            button.connect_clicked(move |_| editor());
            root.append(&button);
        }
        let section = Rc::new_cyclic(|this| Self {
            root,
            list,
            form,
            sender,
            editor,
            options: RefCell::default(),
            spec: RefCell::default(),
            visible: Cell::new(false),
            scanning: Cell::new(false),
            this: this.clone(),
        });
        section.connect_form();
        section
    }

    fn connect_form(&self) {
        let form = &self.form;
        for entry in [
            &form.identity,
            &form.anonymous,
            &form.certificate,
            &form.domain,
        ] {
            entry.connect_changed(self.callback(|section| section.form.sync()));
            entry.connect_activate(self.callback(Self::submit));
        }
        form.password
            .connect_changed(self.callback(|section| section.form.sync()));
        form.password.connect_activate(self.callback(Self::submit));
        for choice in [&form.method, &form.inner, &form.check] {
            for button in &choice.buttons {
                button.connect_toggled(self.callback(|section| section.form.sync()));
            }
        }
        form.submit.connect_clicked(self.callback(Self::submit));
        form.cancel.connect_clicked(self.callback(|section| {
            let sent = section
                .form
                .target
                .borrow()
                .as_ref()
                .is_some_and(|target| target.sent.is_some());
            if sent {
                section.send("cancel", ActionIntent::CancelWifiConnection);
            }
            section.form.close();
            section.render();
        }));
    }

    /// A signal handler that does not keep the section alive.
    fn callback<W>(&self, run: impl Fn(&Self) + 'static) -> impl Fn(&W) + 'static {
        let this = self.this.clone();
        move |_| {
            if let Some(section) = this.upgrade() {
                run(&section);
            }
        }
    }

    fn send(&self, action: &str, intent: ActionIntent) {
        let _ = self.sender.send(ActionRequest {
            origin: control_center_origin(ControlCenterFocus::Network, action),
            intent,
        });
    }

    fn submit(&self) {
        let Some(credentials) = self.form.credentials() else {
            return;
        };
        let id = {
            let mut target = self.form.target.borrow_mut();
            let Some(target) = target.as_mut().filter(|target| target.sent.is_none()) else {
                return;
            };
            target.sent = Some(self.spec.borrow().attempts);
            target.id.clone()
        };
        self.form.show_error(None);
        self.form.sync();
        self.send("join", ActionIntent::JoinWifiNetwork { id, credentials });
    }

    /// Scan only while the page is on screen, and drop entered passwords with it.
    pub(super) fn set_visible(&self, visible: bool) {
        if !visible && self.visible.get() {
            self.form.close();
            self.options.take();
        }
        self.visible.set(visible);
        let scan = visible && self.spec.borrow().wifi_enabled;
        if self.scanning.replace(scan) != scan {
            self.send("scan", ActionIntent::SetWifiScanning { enabled: scan });
        }
    }

    pub(super) fn update(&self, spec: &NetworkManagerSpec) {
        *self.spec.borrow_mut() = spec.clone();
        self.form.update(spec);
        self.render();
    }

    fn render(&self) {
        // Rebuilding drops keyboard focus; hand it to the same control again.
        let focused = self
            .list
            .root()
            .and_then(|root| root.focus())
            .filter(|widget| widget.is_ancestor(&self.list))
            .map(|widget| widget.widget_name());
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        self.list.set_visible(!self.form.is_open());
        if self.form.is_open() {
            return;
        }
        let spec = self.spec.borrow().clone();
        if let Some(error) = &spec.error {
            let label = form_text("bluetooth-error");
            label.set_label(error);
            self.list.append(&label);
        }
        if spec.wifi_enabled {
            self.append_networks(&spec);
        } else if spec.wifi_available {
            self.append_empty("Turn on Wi-Fi to see networks");
        }
        if !spec.vpns.is_empty() {
            self.list.append(&section_eyebrow("VPN"));
            for vpn in &spec.vpns {
                self.list.append(&self.vpn_row(vpn));
            }
        }
        if let Some(name) = focused
            && let Some(widget) = find_named(self.list.upcast_ref(), &name)
        {
            widget.grab_focus();
        }
    }

    fn append_networks(&self, spec: &NetworkManagerSpec) {
        let in_use = |network: &&WifiNetworkState| network.connected || network.operation.is_some();
        let groups: [(&str, Vec<&WifiNetworkState>); 2] = [
            ("Current", spec.networks.iter().filter(in_use).collect()),
            (
                "Saved networks",
                spec.networks
                    .iter()
                    .filter(|network| !in_use(network) && network.saved.is_some())
                    .collect(),
            ),
        ];
        for (title, networks) in groups {
            if networks.is_empty() {
                continue;
            }
            self.list.append(&section_eyebrow(title));
            for network in networks {
                self.append_network(network);
            }
        }

        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        heading.add_css_class("bluetooth-section-heading");
        let label = section_eyebrow("Nearby");
        label.set_hexpand(true);
        heading.append(&label);
        if spec.scanning {
            let spinner = gtk::Spinner::new();
            spinner.add_css_class("bluetooth-scan-spinner");
            spinner.start();
            heading.append(&spinner);
        }
        self.list.append(&heading);
        let mut nearby = spec
            .networks
            .iter()
            .filter(|network| !in_use(network) && network.saved.is_none())
            .peekable();
        if nearby.peek().is_none() {
            self.append_empty(if spec.scanning {
                "Looking for networks…"
            } else {
                "No other networks in range"
            });
        }
        for network in nearby {
            self.append_network(network);
        }
    }

    fn append_empty(&self, text: &str) {
        let empty = gtk::Label::new(Some(text));
        empty.add_css_class("empty-state");
        empty.set_xalign(0.0);
        self.list.append(&empty);
    }

    fn append_network(&self, network: &WifiNetworkState) {
        self.list.append(&self.network_row(network));
        let options = self.options.borrow();
        if let Some(saved) = &network.saved
            && options.uuid.as_ref() == Some(&saved.uuid)
        {
            self.list
                .append(&self.network_options(network, options.confirming));
        }
    }

    fn network_row(&self, network: &WifiNetworkState) -> gtk::Box {
        let action = primary_action(network);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        row.add_css_class("bluetooth-device-row");
        if network.connected {
            row.add_css_class("connected");
        }
        if network.error.is_some() && network.operation.is_none() {
            row.add_css_class("has-error");
        }

        let primary = gtk::Button::new();
        primary.set_widget_name(&format!("{}/primary", network.id));
        primary.add_css_class("bluetooth-device-primary");
        primary.set_has_frame(false);
        primary.set_hexpand(true);
        primary.set_sensitive(
            network.operation.is_none()
                && (action != PrimaryAction::Editor || self.editor.is_some()),
        );
        let detail = network_detail(network);
        let verb = match action {
            PrimaryAction::Options => "Show options for",
            _ => "Connect to",
        };
        primary.update_property(&[
            gtk::accessible::Property::Label(&format!("{verb} {}", network.ssid)),
            gtk::accessible::Property::Description(&format!(
                "{detail}, {}",
                signal_text(network.signal)
            )),
        ]);
        primary.set_child(Some(&row_content(
            signal_icon(network.signal),
            &network.ssid,
            &detail,
            if network.operation.is_some() {
                Trailing::Spinner
            } else if network.connected {
                Trailing::Connected
            } else if network.saved.is_none()
                && !matches!(
                    network.security,
                    WifiSecurity::Open | WifiSecurity::Enhanced
                )
            {
                Trailing::Locked
            } else {
                Trailing::None
            },
        )));
        let target = network.clone();
        primary.connect_clicked(self.callback(move |section| section.select(&target, action)));
        row.append(&primary);

        if network.operation == Some(NetworkOperation::Connecting) {
            let cancel = icon_button(
                "process-stop-symbolic",
                &format!("Stop connecting to {}", network.ssid),
            );
            cancel.add_css_class("bluetooth-forget-button");
            cancel.set_widget_name(&format!("{}/cancel", network.id));
            // Also covers attempts NetworkManager started by itself.
            let intent =
                network
                    .saved
                    .as_ref()
                    .map_or(ActionIntent::CancelWifiConnection, |saved| {
                        ActionIntent::DisconnectNetwork {
                            uuid: saved.uuid.clone(),
                        }
                    });
            cancel.connect_clicked(
                self.callback(move |section| section.send("cancel", intent.clone())),
            );
            row.append(&cancel);
        } else if let Some(saved) = &network.saved {
            let more = icon_button(
                "view-more-symbolic",
                &format!("Options for {}", network.ssid),
            );
            more.add_css_class("network-options-button");
            more.set_widget_name(&format!("{}/options", network.id));
            let uuid = saved.uuid.clone();
            more.connect_clicked(self.callback(move |section| section.toggle_options(&uuid)));
            row.append(&more);
        }
        row
    }

    fn select(&self, network: &WifiNetworkState, action: PrimaryAction) {
        match (action, &network.saved) {
            (PrimaryAction::Options, Some(saved)) => self.toggle_options(&saved.uuid),
            (PrimaryAction::Options, None) => {}
            (PrimaryAction::Connect, Some(saved)) => self.send(
                "connect",
                ActionIntent::ConnectNetwork {
                    uuid: saved.uuid.clone(),
                },
            ),
            (PrimaryAction::Connect | PrimaryAction::Join, _) => self.send(
                "join",
                ActionIntent::JoinWifiNetwork {
                    id: network.id.clone(),
                    credentials: WifiCredentials::None,
                },
            ),
            (PrimaryAction::SignIn, _) => self.sign_in(network),
            (PrimaryAction::Editor, _) => {
                if let Some(editor) = &self.editor {
                    editor();
                }
            }
        }
    }

    fn sign_in(&self, network: &WifiNetworkState) {
        self.options.take();
        self.form.open(network);
        self.render();
    }

    fn toggle_options(&self, uuid: &str) {
        {
            let mut options = self.options.borrow_mut();
            let open = options.uuid.as_deref() == Some(uuid);
            *options = Options {
                uuid: (!open).then(|| uuid.to_string()),
                confirming: false,
            };
        }
        self.render();
    }

    fn confirm_forget(&self, confirming: bool) {
        self.options.borrow_mut().confirming = confirming;
        self.render();
        let name = if confirming { "/keep" } else { "/forget" };
        if let Some(widget) = find_named(self.list.upcast_ref(), name) {
            widget.grab_focus();
        }
    }

    fn network_options(&self, network: &WifiNetworkState, confirming: bool) -> gtk::Box {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("detail-action-row");
        root.add_css_class("network-options");
        let Some(saved) = &network.saved else {
            return root;
        };
        let uuid = saved.uuid.clone();
        if confirming {
            let question = form_text("network-question");
            question.set_label(&format!("Forget {} and its password?", network.ssid));
            root.append(&question);
            let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            actions.set_halign(gtk::Align::End);
            let keep = gtk::Button::with_label("Cancel");
            keep.add_css_class("compact-action");
            keep.set_widget_name("/keep");
            keep.connect_clicked(self.callback(|section| section.confirm_forget(false)));
            let forget = gtk::Button::with_label("Forget");
            forget.add_css_class("destructive-action");
            forget.set_widget_name("/confirm");
            forget.connect_clicked(self.callback(move |section| {
                section.options.take();
                section.send("forget", ActionIntent::ForgetNetwork { uuid: uuid.clone() });
                section.render();
            }));
            actions.append(&keep);
            actions.append(&forget);
            root.append(&actions);
            return root;
        }

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let label = gtk::Label::new(Some("Connect automatically"));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        let autoconnect = gtk::Switch::new();
        autoconnect.set_valign(gtk::Align::Center);
        autoconnect.set_active(saved.autoconnect);
        autoconnect.set_widget_name("/autoconnect");
        autoconnect.update_property(&[gtk::accessible::Property::Label("Connect automatically")]);
        let this = self.this.clone();
        let uuid_for_switch = uuid.clone();
        autoconnect.connect_active_notify(move |toggle| {
            if let Some(section) = this.upgrade() {
                section.send(
                    "autoconnect",
                    ActionIntent::SetNetworkAutoconnect {
                        uuid: uuid_for_switch.clone(),
                        enabled: toggle.is_active(),
                    },
                );
            }
        });
        row.append(&label);
        row.append(&autoconnect);
        root.append(&row);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if network.connected {
            let disconnect = gtk::Button::with_label("Disconnect");
            disconnect.add_css_class("compact-action");
            disconnect.set_widget_name("/disconnect");
            let uuid = uuid.clone();
            disconnect.connect_clicked(self.callback(move |section| {
                section.options.take();
                section.send(
                    "disconnect",
                    ActionIntent::DisconnectNetwork { uuid: uuid.clone() },
                );
                section.render();
            }));
            actions.append(&disconnect);
        }
        if saved.password_editable && network.signal.is_some() {
            let change = gtk::Button::with_label("Change password");
            change.add_css_class("compact-action");
            change.set_widget_name("/password");
            let target = network.clone();
            change.connect_clicked(self.callback(move |section| section.sign_in(&target)));
            actions.append(&change);
        }
        let forget = gtk::Button::with_label("Forget…");
        forget.add_css_class("compact-action");
        forget.set_widget_name("/forget");
        forget.connect_clicked(self.callback(|section| section.confirm_forget(true)));
        actions.append(&forget);
        root.append(&actions);
        root
    }

    fn vpn_row(&self, vpn: &VpnState) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        row.add_css_class("bluetooth-device-row");
        row.add_css_class("detail-action-row");
        row.add_css_class("network-vpn-row");
        if vpn.connected {
            row.add_css_class("connected");
        }
        let detail = match (&vpn.operation, &vpn.error) {
            (Some(NetworkOperation::Connecting), _) => "Connecting…",
            (Some(NetworkOperation::Disconnecting), _) => "Disconnecting…",
            (None, Some(error)) => {
                row.add_css_class("has-error");
                error
            }
            (None, None) if vpn.connected => "Connected",
            (None, None) => "Off",
        };
        let content = row_content(
            "network-vpn-symbolic",
            &vpn.name,
            detail,
            if vpn.operation.is_some() {
                Trailing::Spinner
            } else {
                Trailing::None
            },
        );
        content.set_hexpand(true);
        row.append(&content);
        let toggle = gtk::Switch::new();
        toggle.set_valign(gtk::Align::Center);
        toggle.set_widget_name(&format!("{}/vpn", vpn.uuid));
        // Turning it off while it connects is the way to cancel.
        toggle.set_active(vpn.connected || vpn.operation == Some(NetworkOperation::Connecting));
        toggle.set_sensitive(vpn.operation != Some(NetworkOperation::Disconnecting));
        toggle.update_property(&[gtk::accessible::Property::Label(&format!(
            "VPN {}",
            vpn.name
        ))]);
        let uuid = vpn.uuid.clone();
        let this = self.this.clone();
        toggle.connect_active_notify(move |toggle| {
            let Some(section) = this.upgrade() else {
                return;
            };
            let uuid = uuid.clone();
            section.send(
                "vpn",
                if toggle.is_active() {
                    ActionIntent::ConnectNetwork { uuid }
                } else {
                    ActionIntent::DisconnectNetwork { uuid }
                },
            );
        });
        row.append(&toggle);
        row
    }
}

enum Trailing {
    None,
    Spinner,
    Connected,
    Locked,
}

fn row_content(icon_name: &str, title: &str, detail: &str, trailing: Trailing) -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let icon = gtk::Image::from_icon_name(icon_name);
    icon.add_css_class("bluetooth-device-icon");
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    for (value, class) in [
        (title, "bluetooth-device-title"),
        (detail, "bluetooth-device-detail"),
    ] {
        let label = gtk::Label::new(Some(value));
        label.add_css_class(class);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.append(&label);
    }
    content.append(&icon);
    content.append(&text);
    match trailing {
        Trailing::None => {}
        Trailing::Spinner => {
            let spinner = gtk::Spinner::new();
            spinner.add_css_class("bluetooth-device-spinner");
            spinner.start();
            content.append(&spinner);
        }
        Trailing::Connected | Trailing::Locked => {
            let (icon_name, class) = if matches!(trailing, Trailing::Connected) {
                ("object-select-symbolic", "bluetooth-device-connected")
            } else {
                ("network-wireless-encrypted-symbolic", "network-locked")
            };
            let image = gtk::Image::from_icon_name(icon_name);
            image.add_css_class(class);
            content.append(&image);
        }
    }
    content
}

fn find_named(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    let mut child = root.first_child();
    while let Some(widget) = child {
        if widget.widget_name() == name {
            return Some(widget);
        }
        if let Some(found) = find_named(&widget, name) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SavedNetworkState;
    use std::sync::mpsc::{self, Receiver};

    fn network(ssid: &str, security: WifiSecurity) -> WifiNetworkState {
        WifiNetworkState {
            id: format!("{ssid}:{security:?}"),
            ssid: ssid.into(),
            security,
            signal: Some(3),
            ..WifiNetworkState::default()
        }
    }

    fn saved(ssid: &str) -> WifiNetworkState {
        WifiNetworkState {
            saved: Some(SavedNetworkState {
                uuid: format!("{ssid}-uuid"),
                autoconnect: true,
                password_editable: true,
            }),
            ..network(ssid, WifiSecurity::Personal)
        }
    }

    #[test]
    fn selecting_a_network_never_disconnects_or_sends_a_known_bad_password() {
        let mut home = saved("Home");
        assert_eq!(primary_action(&home), PrimaryAction::Connect);
        home.needs_password = true;
        assert_eq!(primary_action(&home), PrimaryAction::SignIn);
        home.saved.as_mut().unwrap().password_editable = false;
        assert_eq!(primary_action(&home), PrimaryAction::Connect);
        home.connected = true;
        assert_eq!(primary_action(&home), PrimaryAction::Options);
        let far = WifiNetworkState {
            signal: None,
            ..saved("Far")
        };
        assert_eq!(primary_action(&far), PrimaryAction::Options);
        for (security, action) in [
            (WifiSecurity::Open, PrimaryAction::Join),
            (WifiSecurity::Enhanced, PrimaryAction::Join),
            (WifiSecurity::Personal, PrimaryAction::SignIn),
            (WifiSecurity::Enterprise, PrimaryAction::SignIn),
            (WifiSecurity::Legacy, PrimaryAction::Editor),
        ] {
            assert_eq!(primary_action(&network("New", security)), action);
        }
    }

    #[test]
    fn details_put_progress_before_errors_and_flag_open_networks() {
        let mut cafe = network("Cafe", WifiSecurity::Open);
        assert_eq!(network_detail(&cafe), "Not encrypted");
        cafe.connected = true;
        assert_eq!(network_detail(&cafe), "Connected · Not encrypted");
        cafe.error = Some("Failed".into());
        assert_eq!(network_detail(&cafe), "Failed");
        cafe.operation = Some(NetworkOperation::Connecting);
        assert_eq!(network_detail(&cafe), "Connecting…");
    }

    #[test]
    fn sign_in_requires_what_the_chosen_method_needs() {
        let personal = |password: &str| {
            SignIn {
                password: password.into(),
                ..SignIn::default()
            }
            .credentials(WifiSecurity::Personal, false)
        };
        assert_eq!(personal("short"), None);
        assert!(personal("long enough").is_some());

        let mut login = SignIn {
            identity: " student ".into(),
            password: "pw".into(),
            ..SignIn::default()
        };
        let enterprise = |login: &SignIn| login.credentials(WifiSecurity::Enterprise, false);
        // Trusting every public authority without a name proves nothing.
        assert_eq!(enterprise(&login), None);
        login.domain = "radius.example.org".into();
        let Some(WifiCredentials::Enterprise(details)) = enterprise(&login) else {
            panic!("complete sign-in was rejected");
        };
        assert_eq!(details.identity, "student");

        login.check = LoginCheck::File;
        login.certificate = "relative.pem".into();
        assert_eq!(enterprise(&login), None);
        login.certificate = "/etc/ssl/uni.pem".into();
        assert!(enterprise(&login).is_some());

        login.domain.clear();
        login.method = LoginMethod::Pwd;
        assert!(enterprise(&login).is_some());
        login.identity.clear();
        assert_eq!(enterprise(&login), None);
        // A saved sign-in only needs its new password.
        assert_eq!(
            login.credentials(WifiSecurity::Enterprise, true),
            Some(WifiCredentials::Password(Secret::new("pw")))
        );
    }

    fn section() -> (Rc<WifiSection>, Receiver<ActionRequest>, gtk::Window) {
        gtk::init().unwrap();
        let (sender, requests) = mpsc::channel();
        let section = WifiSection::new(sender, None);
        let window = gtk::Window::new();
        window.set_child(Some(&section.root));
        window.present();
        (section, requests, window)
    }

    fn click(section: &WifiSection, name: &str) {
        find_named(section.list.upcast_ref(), name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .downcast::<gtk::Button>()
            .unwrap()
            .emit_clicked();
    }

    #[test]
    #[ignore = "requires a GTK display; run separately with --ignored"]
    fn the_form_survives_scans_and_follows_its_own_attempt() {
        let (section, requests, window) = section();
        let home = network("Home", WifiSecurity::Personal);
        let mut spec = NetworkManagerSpec {
            wifi_available: true,
            wifi_enabled: true,
            networks: vec![WifiNetworkState {
                error: Some("An older error".into()),
                ..home.clone()
            }],
            ..NetworkManagerSpec::default()
        };
        section.update(&spec);
        section.set_visible(true);
        assert_eq!(
            requests.try_recv().unwrap().intent,
            ActionIntent::SetWifiScanning { enabled: true }
        );
        click(&section, "Home:Personal/primary");
        assert!(section.form.root.is_visible() && !section.list.is_visible());
        section.form.password.set_text("short");
        assert!(!section.form.submit.is_sensitive());
        section.form.password.set_text("hunter22");

        // A scan result arrives while typing.
        spec.networks.push(network("Cafe", WifiSecurity::Open));
        section.update(&spec);
        assert_eq!(section.form.password.text(), "hunter22");

        section.form.submit.emit_clicked();
        assert_eq!(
            requests.try_recv().unwrap().intent,
            ActionIntent::JoinWifiNetwork {
                id: home.id.clone(),
                credentials: WifiCredentials::Password(Secret::new("hunter22")),
            }
        );
        // The older error is still in the state but is not this attempt's.
        section.update(&spec);
        assert!(section.form.spinner.is_spinning() && !section.form.error.is_visible());

        spec.attempts += 1;
        spec.networks[0].error = Some("The password was not accepted.".into());
        section.update(&spec);
        assert!(section.form.error.is_visible() && section.form.submit.is_sensitive());
        assert_eq!(section.form.password.text(), "hunter22");

        section.form.submit.emit_clicked();
        requests.try_recv().unwrap();
        spec.attempts += 1;
        spec.networks[0].error = None;
        spec.networks[0].connected = true;
        section.update(&spec);
        assert!(!section.form.is_open() && section.list.is_visible());
        assert_eq!(section.form.password.text(), "");

        // Leaving the page drops a half-typed password.
        section.sign_in(&home);
        section.form.password.set_text("secret");
        section.set_visible(false);
        assert_eq!(section.form.password.text(), "");
        assert_eq!(
            requests.try_recv().unwrap().intent,
            ActionIntent::SetWifiScanning { enabled: false }
        );
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display; run separately with --ignored"]
    fn options_stay_open_across_updates_and_forgetting_asks_first() {
        let (section, requests, window) = section();
        let mut spec = NetworkManagerSpec {
            wifi_available: true,
            wifi_enabled: true,
            networks: vec![WifiNetworkState {
                connected: true,
                ..saved("Home")
            }],
            ..NetworkManagerSpec::default()
        };
        section.update(&spec);
        click(&section, "Home:Personal/primary");
        assert!(requests.try_recv().is_err());
        click(&section, "/forget");
        spec.networks[0].signal = Some(1);
        section.update(&spec);
        click(&section, "/keep");
        assert!(requests.try_recv().is_err());
        click(&section, "/forget");
        click(&section, "/confirm");
        assert_eq!(
            requests.try_recv().unwrap().intent,
            ActionIntent::ForgetNetwork {
                uuid: "Home-uuid".into()
            }
        );
        // Redrawing switches must not send anything.
        spec.vpns = vec![VpnState {
            uuid: "vpn".into(),
            name: "Work".into(),
            connected: true,
            ..VpnState::default()
        }];
        section.update(&spec);
        click(&section, "Home:Personal/options");
        section.update(&spec);
        assert!(requests.try_recv().is_err());
        let toggle = find_named(section.list.upcast_ref(), "vpn/vpn")
            .unwrap()
            .downcast::<gtk::Switch>()
            .unwrap();
        toggle.set_active(false);
        assert_eq!(
            requests.try_recv().unwrap().intent,
            ActionIntent::DisconnectNetwork { uuid: "vpn".into() }
        );
        let weak = Rc::downgrade(&section);
        window.set_child(None::<&gtk::Widget>);
        window.close();
        drop((section, toggle));
        assert!(weak.upgrade().is_none());
    }
}

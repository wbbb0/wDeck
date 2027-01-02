use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum State {
    #[default]
    Waiting,
    Connected,
    Outdated,
    Repair,
}

#[derive(Default)]
pub(crate) struct Status<'a> {
    pub state: State,
    pub reason: &'a str,
    pub published: bool,
    pub install_hint: bool,
    pub firefox_open: bool,
    pub busy: bool,
    pub ask_location: bool,
}
#[derive(Default, Clone)]
pub(crate) struct Intent {
    pub id: Uuid,
    pub name: String,
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    HideInstallHint,
    Install,
    Open,
    Check,
    Repair,
    AskLocation(bool),
    Recover(Uuid),
    Discard(Uuid),
}

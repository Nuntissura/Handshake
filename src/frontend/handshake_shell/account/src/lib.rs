//! The account page of the product window: sign in, make the first account, choose or make a workspace, sign out.
//!
//! While nobody is signed in and no workspace is open, the window shows only this page; later it stands above the other
//! parts when asked for. Everything it does goes through [`Backend`] and [`App`]; it keeps nothing itself.

use std::rc::Rc;
use std::time::{Duration, Instant};

use handshake_page_view::{part as page_part, Act, Actor, Block, Button, Field, List, Look, Page, Place, Row, Wish, Words};
use handshake_shell_app::{Act as AppAct, App, Seen};
use handshake_shell_backend::{Action, Backend, SignIn};
use handshake_shell_part::Part;
use zeroize::Zeroize;

/// The id of the part, for what shows it.
pub const PART: &str = "account";

const NAME: &str = "account.name";
const PASSWORD: &str = "account.password";
const SUBMIT: &str = "account.submit";
const CHECK_SETUP: &str = "account.check-setup";
const CANCEL_WAITING: &str = "account.cancel-waiting";
const CHECK_SESSION: &str = "account.check-session";
const LOG_OUT: &str = "account.logout";
const WORKSPACES: &str = "account.workspaces";
const READ_WORKSPACES: &str = "account.read-workspaces";
const WORKSPACE_NAME: &str = "account.workspace-name";
const CREATE_WORKSPACE: &str = "account.create-workspace";
const START_BACKEND: &str = "account.start-backend";
/// What the client says when the backend refuses a name with its password.
const DENIED: &str = "Account authentication denied";
const TRY_AGAIN: &str = "account.try-again";
const CLOSE: &str = "account.close";

pub fn part(backend: &Rc<Backend>, app: &Rc<App>) -> Box<dyn Part> {
    let page = AccountPage { backend: Rc::clone(backend), app: Rc::clone(app), hide: false };
    page_part(PART, "Account", Place::Above { width: 440.0, height: 560.0 }, Box::new(page))
}

struct AccountPage {
    backend: Rc<Backend>,
    app: Rc<App>,
    hide: bool,
}

fn button(id: &str, label: &str, disabled: Option<&str>) -> Button {
    Button {
        id: id.to_owned(),
        label: label.to_owned(),
        name: label.to_owned(),
        ask: None,
        disabled: disabled.map(str::to_owned),
        on: None,
    }
}

fn field(id: &str, name: &str, value: &str) -> Field {
    Field { id: id.to_owned(), name: name.to_owned(), value: value.to_owned(), hint: name.to_owned(), error: None }
}

fn text(text: impl Into<String>, look: Look) -> Block {
    Block::Text(Words::new(text, look))
}

fn message(id: &str, text: impl Into<String>, look: Look) -> Block {
    Block::Message { id: id.to_owned(), words: Words::new(text, look) }
}

fn seconds(time: Duration) -> String {
    match time.as_secs() {
        1 => "1 second".to_owned(),
        count => format!("{count} seconds"),
    }
}

/// From this time on the person can begin anew by hand.
const LONG: Duration = Duration::from_secs(30);

/// What the person waits for, and how long already. The line above it says what is done; a screen reader does not read
/// every second aloud.
fn waiting(seen: &Seen, blocks: &mut Vec<Block>) {
    let Some(waiting) = seen.waiting else { return };
    let (now, mut long) = (Instant::now(), false);
    let time = now.duration_since(waiting.since);
    let line = match waiting.again_at {
        Some(at) => {
            long = true;
            format!("The next try is in {}. Waiting for {}.", seconds(at.saturating_duration_since(now)), seconds(time))
        }
        None if time >= LONG => {
            long = true;
            format!("This takes longer than usual: {}. It opens by itself as soon as the backend is ready.", seconds(time))
        }
        None if seen.workspaces.is_empty() => format!("The backend reads the list of your workspaces: {}.", seconds(time)),
        None => format!(
            "The backend answers and now opens the data. Just after a start that can take half a minute: {} so far.",
            seconds(time)
        ),
    };
    blocks.push(text(line, Look::Busy));
    if long {
        blocks.push(Block::Buttons(vec![button(TRY_AGAIN, "Try again now", None)]));
    }
}

fn signed_out(sign_in: &SignIn, blocks: &mut Vec<Block>) {
    let busy = if sign_in.is_held() {
        Some("It waits for the backend.")
    } else {
        sign_in.is_pending().then_some("The backend is asked now.")
    };
    let first_account = sign_in.setup_required() == Some(true);
    let line = match sign_in.setup_required() {
        Some(true) => "No account exists yet. Create the first account. Password: at least 12 characters.",
        Some(false) if sign_in.account_was_created() => "The account was created. Log in now.",
        Some(false) => "Log in to your account.",
        None => "Log in or choose \"Check setup\" if you have no account.",
    };
    blocks.push(message("account.sign-in-line", line, Look::Normal));
    blocks.push(Block::Field(field(NAME, "Account name", &sign_in.account_name)));
    blocks.push(Block::Secret(field(PASSWORD, "Password", &sign_in.password)));
    let submit = if first_account { "Create the first account" } else { "Log in" };
    blocks.push(Block::Buttons(vec![button(SUBMIT, submit, busy), button(CHECK_SETUP, "Check setup", busy)]));
}

fn signed_in(sign_in: &SignIn, seen: &Seen, leaving: bool, down: bool, blocks: &mut Vec<Block>) {
    let busy = if leaving {
        Some("Everything is being stored before the log out.")
    } else {
        sign_in.is_pending().then_some("The backend is asked now.")
    };
    blocks.push(message("account.current", "Signed in", Look::Good));
    blocks.push(Block::Heading(Words::new("Workspaces", Look::Strong)));
    if seen.workspace.is_none() && !seen.line.is_empty() {
        blocks.push(message("account.workspace-line", seen.line.clone(), Look::Normal));
        if let Some(details) = &seen.details {
            blocks.push(text(details.clone(), Look::Small));
        }
        if !down {
            waiting(seen, blocks);
        }
    }
    if !seen.workspaces.is_empty() {
        let (all, open) = (seen.workspaces.clone(), seen.workspace.clone());
        let selected = all.iter().position(|workspace| Some(&workspace.id) == open.as_ref());
        blocks.push(Block::List(List {
            id: WORKSPACES.to_owned(),
            name: "Workspaces".to_owned(),
            rows: all.len(),
            selected,
            shown: all.len().min(6),
            field: None,
            row: Rc::new(move |row| {
                let Some(workspace) = all.get(row) else { return Row::default() };
                let mut words = vec![Words::new(workspace.name.clone(), Look::Normal)];
                if selected == Some(row) {
                    words.push(Words::new("   open", Look::Good));
                }
                Row { words, ..Row::default() }
            }),
        }));
    }
    blocks.push(Block::Field(field(WORKSPACE_NAME, "New workspace name", &sign_in.workspace_name)));
    let unnamed = sign_in.workspace_name.trim().is_empty().then_some("Type a name first.");
    blocks.push(Block::Buttons(vec![
        button(CREATE_WORKSPACE, "Create workspace", busy.or(unnamed)),
        button(READ_WORKSPACES, "Read the list again", busy),
    ]));
    blocks.push(Block::Buttons(vec![
        button(CHECK_SESSION, "Check session", busy),
        button(LOG_OUT, "Log out", busy),
    ]));
}

impl AccountPage {
    /// The main button. What is open stays kept for its own account, so a second log in needs no question.
    fn submit(&self) {
        let action = self.backend.sign_in(|sign_in| {
            let free = !sign_in.is_pending() && !sign_in.is_held();
            free.then(|| sign_in.submit().unwrap_or_else(|| sign_in.confirm_discard()))
        });
        if let Some(action) = action {
            self.backend.press(action);
        }
    }

    fn create_workspace(&self) {
        if self.backend.sign_in(|sign_in| sign_in.can_create_first_workspace()) {
            self.backend.press(Action::CreateWorkspace);
        }
    }

    fn press(&mut self, id: &str) {
        match id {
            SUBMIT => self.submit(),
            CHECK_SETUP => self.backend.press(Action::CheckSetup),
            CANCEL_WAITING => self.backend.sign_in(SignIn::cancel_held),
            CHECK_SESSION => self.backend.press(Action::CheckSession),
            LOG_OUT => self.backend.press(Action::LogOut),
            READ_WORKSPACES => self.app.act(AppAct::ReadWorkspaces),
            CREATE_WORKSPACE => self.create_workspace(),
            START_BACKEND => self.backend.start_again(),
            TRY_AGAIN => self.app.act(AppAct::TryAgain),
            CLOSE => self.hide = true,
            _ => {}
        }
    }

    fn typed(&self, id: &str, mut text: String) {
        self.backend.sign_in(|sign_in| match id {
            // What a waiting log in will send does not change under it.
            NAME | PASSWORD if sign_in.is_held() => text.zeroize(),
            NAME => sign_in.account_name = text,
            PASSWORD => {
                sign_in.password.zeroize();
                sign_in.password = text;
            }
            WORKSPACE_NAME => sign_in.workspace_name = text,
            _ => {}
        });
    }
}

impl Page for AccountPage {
    fn blocks(&self) -> Vec<Block> {
        let mut blocks = Vec::new();
        let (line, can_start) = self.backend.line();
        let down = self.backend.is_down();
        let leaving = self.backend.is_leaving();
        let account = self.backend.account().is_some();
        let seen = self.app.seen();
        blocks.push(Block::Heading(Words::new("Account", Look::Strong)));
        if down || can_start {
            // With the button it has stopped; without it something goes on.
            blocks.push(message("account.backend", line, if can_start { Look::Bad } else { Look::Busy }));
            if let Some(since) = self.backend.silent_since().filter(|_| !can_start) {
                blocks.push(text(format!("Waiting for {}.", seconds(since.elapsed())), Look::Busy));
            }
            if account {
                blocks.push(text("Your open work stays, and files on this computer can be saved.", Look::Quiet));
            }
        }
        if !down && !account && self.backend.is_of_another() {
            let text = "The backend was started by another program, and signs in people only there. Close that program, \
                        then start this one again.";
            blocks.push(message("account.other-program", text, Look::Busy));
        }
        if can_start {
            blocks.push(Block::Buttons(vec![button(START_BACKEND, "Start the backend again", None)]));
        }
        self.backend.sign_in_seen(|sign_in| {
            if account {
                signed_in(sign_in, &seen, leaving, down, &mut blocks);
            } else {
                signed_out(sign_in, &mut blocks);
            }
            if sign_in.is_held() {
                let waiting = "The backend does not answer yet. This is sent as soon as it does.";
                blocks.push(message("account.waiting", waiting, Look::Busy));
                blocks.push(Block::Buttons(vec![button(CANCEL_WAITING, "Cancel", None)]));
            }
            if let Some(error) = sign_in.error() {
                let error = if error == DENIED { "The account name or the password is not right." } else { error };
                blocks.push(message("account.error", error, Look::Bad));
            }
        });
        if let Some(why) = self.backend.refused() {
            blocks.push(message("account.refused", why, Look::Bad));
        }
        // Before that there is nothing behind the page.
        if account && (seen.workspace.is_some() || down) && !leaving {
            blocks.push(Block::Buttons(vec![button(CLOSE, "Close", None)]));
        }
        blocks
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        match act {
            Act::Press(id) => self.press(&id),
            Act::Type(id, text) => self.typed(&id, text),
            Act::Enter(id) => match id.as_str() {
                NAME | PASSWORD if self.backend.account().is_none() => self.submit(),
                WORKSPACE_NAME => self.create_workspace(),
                _ => {}
            },
            Act::Pick(id, row) if id == WORKSPACES => {
                if let Some(workspace) = self.app.seen().workspaces.get(row) {
                    self.app.act(AppAct::OpenWorkspace(workspace.id.clone()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The seconds go on while somebody waits.
    fn again(&self) -> Option<Duration> {
        let waits = self.backend.silent_since().is_some() || self.app.seen().waiting.is_some();
        waits.then_some(Duration::from_secs(1))
    }

    fn wishes(&mut self) -> Vec<Wish> {
        if std::mem::take(&mut self.hide) { vec![Wish::Hide] } else { Vec::new() }
    }
}

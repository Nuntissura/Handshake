//! The one way from the product window to the person's backend.
//!
//! [`Backend`] starts the backend that lies beside the program, watches whether it answers, keeps the session of the
//! person and sends requests with it. It lives on the window's thread; calls run on threads of its own and wake the
//! window when they are done. Every part gets it in its context:
//!
//! ```ignore
//! fn backend_changed(&mut self, context: &mut PartContext<'_>) {       // after signing in, and when it answers again
//!     let request = context.backend.request(Method::GET, "/workspaces");
//!     self.list = Some(context.backend.run(request.json()));
//! }
//! fn woken(&mut self, _: &mut PartContext<'_>) {
//!     if let Some(answer) = self.list.as_mut().and_then(Running::take) { self.show(answer); }
//! }
//! ```

mod channel;
mod running;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use handshake_app_state_background::{BackendReach, Edge, HealthInfo};
pub use handshake_app_state_session::{self as session, Action, AuthenticatedContext, SignIn};
pub use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use handshake_own_backend::{BackendState, OwnBackend};
pub use reqwest::{Method, RequestBuilder};
pub use running::Running;
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;

/// How long the window waits for what is being stored, before a log out and before it closes.
const STORE_BEFORE_LOG_OUT: Duration = Duration::from_secs(5);
const STORE_BEFORE_END: Duration = Duration::from_millis(2500);
const LOG_OUT_AT_END: Duration = Duration::from_millis(1500);

/// What others follow with [`Backend::follow`].
#[derive(Clone)]
pub enum Event {
    /// Somebody signed in, or nobody is signed in any more.
    Account(Option<Arc<AuthenticatedContext>>),
    /// The backend went away, or answers again. One that was started again is first down.
    Reach { down: bool },
    /// The person made a workspace on the sign-in page.
    WorkspaceCreated,
}

type Wake = Arc<dyn Fn() + Send + Sync>;
/// Stores what waits; the message comes when that is done.
type Store = Box<dyn Fn() -> mpsc::Receiver<()>>;

pub struct Backend {
    address: String,
    /// Ties the session to this window.
    channel: String,
    own: Option<OwnBackend>,
    /// Why the backend beside the program was not started.
    not_started: Option<String>,
    runtime: Cell<Option<Runtime>>,
    handle: Handle,
    wake: Wake,
    /// Set once the window can be woken.
    window: Arc<std::sync::OnceLock<Wake>>,
    followers: RefCell<Vec<Box<dyn Fn(&Event)>>>,
    stores: RefCell<Vec<Store>>,
    inner: RefCell<Inner>,
}

struct Inner {
    sign_in: SignIn,
    pressed: Option<Action>,
    /// A log out waits until everything is stored.
    leaving: Option<Arc<AtomicBool>>,
    /// The person pressed "Log out", and the window has not asked its parts yet.
    log_out_asked: bool,
    /// The session ends, or ended, because of a log out.
    logged_out: bool,
    /// Why the account that signed in was sent away again.
    refused: Option<String>,
    reach: BackendReach,
    /// Since when it does not answer.
    silent_since: Option<Instant>,
    /// It answered once since the window opened.
    has_answered: bool,
    sender: mpsc::Sender<Result<HealthInfo, String>>,
    answers: mpsc::Receiver<Result<HealthInfo, String>>,
    timer: Option<JoinHandle<()>>,
    account: Option<Arc<AuthenticatedContext>>,
    /// What the sign-in page showed of all this.
    seen: String,
}

impl Backend {
    /// Starts the backend beside this program, if there is one, and begins to watch. Call it before there are other
    /// threads: it gives this process the name of the computer that the backend gets.
    ///
    /// # Errors
    ///
    /// What the person is told: the address is not one of this computer, or Windows gives no thread or random number.
    pub fn open() -> Result<Self, String> {
        let address = handshake_own_backend::address()?;
        let launch = handshake_own_backend::beside_app(address);
        let window: Arc<std::sync::OnceLock<Wake>> = Arc::default();
        let waiting = window.clone();
        let wake: Wake = Arc::new(move || {
            if let Some(wake) = waiting.get() {
                wake();
            }
        });
        let told = wake.clone();
        let channel = channel()?;
        let token = channel.clone();
        let start = move |launch| OwnBackend::start(launch, move |data| channel::write(data, &token), move || told());
        let (own, not_started) = match launch {
            Ok(launch) => (launch.map(start), None),
            Err(error) => (None, Some(format!("The backend was not started: {error}"))),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build();
        let runtime = runtime.map_err(|error| format!("No threads for the backend: {error}"))?;
        let (sender, answers) = mpsc::channel();
        let mut sign_in = SignIn::default();
        // Nothing of a person is on the screen before the first sign-in.
        sign_in.nothing_to_discard = true;
        Ok(Self {
            address: base(address),
            channel,
            own,
            not_started,
            handle: runtime.handle().clone(),
            runtime: Cell::new(Some(runtime)),
            wake,
            window,
            followers: RefCell::default(),
            stores: RefCell::default(),
            inner: RefCell::new(Inner {
                sign_in,
                pressed: None,
                leaving: None,
                log_out_asked: false,
                logged_out: false,
                refused: None,
                reach: BackendReach::default(),
                silent_since: Some(Instant::now()),
                has_answered: false,
                sender,
                answers,
                timer: None,
                account: None,
                seen: String::new(),
            }),
        })
    }

    /// `http://` and the address, without a slash at the end.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Who is signed in now. It ends by itself: every request made with it is then refused.
    pub fn account(&self) -> Option<Arc<AuthenticatedContext>> {
        self.inner.borrow().account.clone()
    }

    pub fn is_down(&self) -> bool {
        !self.inner.borrow().reach.answers()
    }

    /// Since when the backend does not answer.
    pub fn silent_since(&self) -> Option<Instant> {
        self.inner.borrow().silent_since
    }

    /// A request of the signed-in person to `path`, which begins with a slash.
    pub fn request(&self, method: Method, path: &str) -> AuthenticatedRequest {
        self.request_with(method, path, |request| request)
    }

    /// The same, with a body, a query or another time limit.
    pub fn request_with(
        &self,
        method: Method,
        path: &str,
        with: impl FnOnce(RequestBuilder) -> RequestBuilder,
    ) -> AuthenticatedRequest {
        let client = shared_client();
        let request = with(client.request(method, format!("{}{path}", self.address)));
        AuthenticatedRequest::new(client, self.account(), request)
    }

    /// Run this beside the window and wake the window when it is done. Dropping the result stops it.
    pub fn run<T: Send + 'static>(&self, work: impl Future<Output = T> + Send + 'static) -> Running<T> {
        Running::start(&self.handle, self.wake.clone(), work)
    }

    /// For crates that start their calls themselves.
    pub fn runtime(&self) -> &Handle {
        &self.handle
    }

    /// Called on the window's thread for every [`Event`].
    pub fn follow(&self, follower: impl Fn(&Event) + 'static) {
        self.followers.borrow_mut().push(Box::new(follower));
    }

    /// Called before a log out and before the end, while the session still holds.
    pub fn store_first(&self, store: impl Fn() -> mpsc::Receiver<()> + 'static) {
        self.stores.borrow_mut().push(Box::new(store));
    }

    /// The fields and questions of the sign-in, for the page that shows them.
    pub fn sign_in<R>(&self, does: impl FnOnce(&mut SignIn) -> R) -> R {
        let result = does(&mut self.inner.borrow_mut().sign_in);
        (self.wake)();
        result
    }

    /// Only looks, and wakes nothing.
    pub fn sign_in_seen<R>(&self, looks: impl FnOnce(&SignIn) -> R) -> R {
        looks(&self.inner.borrow().sign_in)
    }

    /// Do this step of the sign-in. Before the backend answers, a log in waits for it.
    /// A log out begins once the window asked its parts, see [`Backend::take_log_out_asked`].
    pub fn press(&self, action: Action) {
        {
            let mut inner = self.inner.borrow_mut();
            match action {
                Action::LogOut => inner.log_out_asked = true,
                action => inner.pressed = Some(action),
            }
        }
        (self.wake)();
    }

    /// For the window, once for each press: ask about unsaved work, then call [`Backend::log_out`].
    pub fn take_log_out_asked(&self) -> bool {
        std::mem::take(&mut self.inner.borrow_mut().log_out_asked)
    }

    /// Nothing is lost any more: store what waits and end the session.
    pub fn log_out(&self) {
        {
            let mut inner = self.inner.borrow_mut();
            (inner.pressed, inner.logged_out) = (Some(Action::LogOut), true);
        }
        (self.wake)();
    }

    /// Sends the account that just signed in away again, and says why on the sign-in page.
    pub fn refuse(&self, why: &str) {
        self.inner.borrow_mut().refused = Some(why.to_owned());
        self.log_out();
    }

    /// Why the last account was sent away.
    pub fn refused(&self) -> Option<String> {
        self.inner.borrow().refused.clone()
    }

    /// The person is logging out.
    pub fn is_leaving(&self) -> bool {
        let inner = self.inner.borrow();
        inner.logged_out && inner.account.is_some()
    }

    /// Nobody is signed in because the person logged out, and not because the session ended by itself.
    pub fn was_logged_out(&self) -> bool {
        let inner = self.inner.borrow();
        inner.logged_out && inner.account.is_none() && inner.refused.is_none()
    }

    /// How the backend is doing, and whether the person can start it again.
    pub fn line(&self) -> (String, bool) {
        let inner = self.inner.borrow();
        let down = inner.reach.is_down();
        if let Some(notice) = self.own.as_ref().and_then(|own| own.notice(down)) {
            return notice;
        }
        match &self.not_started {
            Some(why) if !inner.reach.answers() => (why.clone(), false),
            _ if !inner.has_answered => ("The backend is starting.".to_owned(), false),
            _ if down => ("The backend does not answer. Handshake keeps asking.".to_owned(), false),
            _ => (inner.reach.line(), false),
        }
    }

    /// One line for the foot of the window: who is signed in, and what works without the backend.
    pub fn foot(&self) -> String {
        let (answers, signed_in, starts) = {
            let inner = self.inner.borrow();
            (inner.reach.answers(), inner.account.is_some(), !inner.has_answered && self.not_started.is_none())
        };
        if starts && !self.line().1 {
            return "The backend is starting.".to_owned();
        }
        match (answers, signed_in) {
            (true, true) => "Signed in. Click here for the account and the workspaces.".to_owned(),
            (true, false) => "Nobody is signed in.".to_owned(),
            (false, true) => "The backend does not answer. Your open work stays, and files can be saved. Click here for more.".to_owned(),
            (false, false) => "The backend does not answer: nobody can sign in now.".to_owned(),
        }
    }

    /// The backend belongs to another program: it signs in nobody here.
    pub fn is_of_another(&self) -> bool {
        self.own.as_ref().is_some_and(|own| own.state() == BackendState::FoundRunning)
    }

    pub fn start_again(&self) {
        if let Some(own) = &self.own {
            own.start_again();
        }
    }

    /// For the window: how it is woken. Once.
    pub fn woken_with(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.window.set(Arc::new(wake));
    }

    /// For the window: take in what has arrived and send what is next, after every wake and input.
    pub fn drive(&self) -> Driven {
        let mut events = Vec::new();
        let mut inner = self.inner.borrow_mut();
        let inner = &mut *inner;
        let answer = inner.answers.try_iter().last();
        let reach = inner.reach.update(Instant::now(), true, answer);
        inner.has_answered |= inner.reach.answers();
        inner.silent_since = if inner.reach.answers() { None } else { inner.silent_since.or_else(|| Some(Instant::now())) };
        if self.own.as_ref().is_some_and(OwnBackend::take_restarted) && reach.edge != Some(Edge::Back) {
            events.push(Event::Reach { down: true });
            events.push(Event::Reach { down: false });
        }
        match reach.edge {
            Some(Edge::Lost) => events.push(Event::Reach { down: true }),
            Some(Edge::Back) => events.push(Event::Reach { down: false }),
            None => {}
        }
        if reach.ask {
            let (address, sender, wake) = (self.address.clone(), inner.sender.clone(), self.wake.clone());
            self.handle.spawn(async move {
                let _ = sender.send(handshake_backend_health::ask(&address).await);
                wake();
            });
        }
        if reach.answered {
            inner.sign_in.ask_setup_once();
        }
        self.drive_sign_in(inner);
        if inner.sign_in.take_workspace_created() {
            events.push(Event::WorkspaceCreated);
        }
        let _ = (inner.sign_in.take_reset_requested(), inner.sign_in.take_sign_out_asked());
        let now = inner.sign_in.context().filter(|account| account.is_active());
        let same = match (now, &inner.account) {
            (Some(now), Some(before)) => Arc::ptr_eq(now, before),
            (None, None) => true,
            _ => false,
        };
        if !same {
            if now.is_some() {
                (inner.refused, inner.logged_out) = (None, false);
            }
            inner.account = now.cloned();
            if inner.account.is_none() && inner.logged_out {
                inner.sign_in.account_name.clear();
                inner.sign_in.workspace_name.clear();
            }
            events.push(Event::Account(inner.account.clone()));
        }
        // A log out that failed: the session still holds.
        if inner.account.is_some() && inner.pressed.is_none() && inner.leaving.is_none() && !inner.sign_in.is_pending() {
            inner.logged_out = false;
        }
        // The next look without an event: the next question to the backend, or the end of the sign-in time.
        let after = [reach.wake.map(|wake| wake.after), inner.sign_in.wake_after()].into_iter().flatten().min();
        if let Some(after) = after {
            let wake = self.wake.clone();
            let timer = self.handle.spawn(async move {
                tokio::time::sleep(after).await;
                wake();
            });
            if let Some(earlier) = inner.timer.replace(timer) {
                earlier.abort();
            }
        }
        let sign_in = &inner.sign_in;
        let shows = format!(
            "{:?}{}{}{}{:?}{:?}{}{}",
            sign_in.error(), sign_in.is_pending(), sign_in.is_held(), sign_in.asks_to_discard(),
            sign_in.setup_required(), inner.reach.health(), inner.leaving.is_some(),
            self.own.as_ref().map(|own| format!("{:?}", own.state())).unwrap_or_default(),
        );
        let shows_other = shows != inner.seen;
        inner.seen = shows;
        Driven { changed: !events.is_empty(), redraw: shows_other, events }
    }

    /// For the window: tell the followers. Apart from [`Backend::drive`], so that they may call this again.
    pub fn tell(&self, driven: &Driven) {
        for event in &driven.events {
            for follower in self.followers.borrow().iter() {
                follower(event);
            }
        }
    }

    fn drive_sign_in(&self, inner: &mut Inner) {
        inner.sign_in.backend_unanswered = !inner.reach.answers();
        let by_itself = inner.sign_in.update(true);
        let mut pressed = inner.pressed.take_if(|_| !inner.sign_in.is_pending());
        if pressed == Some(Action::LogOut) && inner.leaving.is_none() {
            pressed = None;
            inner.leaving = Some(self.store(STORE_BEFORE_LOG_OUT));
        }
        if inner.leaving.as_ref().is_some_and(|stored| stored.load(Ordering::Acquire)) {
            inner.leaving = None;
            pressed = inner.sign_in.context().is_some().then_some(Action::LogOut);
        }
        let is_press = pressed.is_some();
        if let Some(action) = inner.sign_in.settle(pressed.or(by_itself), is_press) {
            if let Some(job) = inner.sign_in.begin(action, &self.address, self.channel.clone()) {
                let wake = self.wake.clone();
                self.handle.spawn(async move {
                    handshake_backend_account::run(job).await;
                    wake();
                });
            }
        }
    }

    /// Stores beside the window; true in the answer once that is done or the time is over.
    fn store(&self, limit: Duration) -> Arc<AtomicBool> {
        let done = Arc::new(AtomicBool::new(false));
        let waiting: Vec<_> = self.stores.borrow().iter().map(|store| store()).collect();
        let (told, wake) = (done.clone(), self.wake.clone());
        self.handle.spawn_blocking(move || {
            wait_for(waiting, limit);
            told.store(true, Ordering::Release);
            wake();
        });
        done
    }

    /// For the window, as the last call: stores what waits, ends the session and stops the threads. The backend that was
    /// started here ends by itself once this process is gone.
    pub fn end(&self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        if self.account().is_some() {
            wait_for(self.stores.borrow().iter().map(|store| store()).collect(), STORE_BEFORE_END);
        }
        let deadline = Instant::now() + LOG_OUT_AT_END;
        let session = self.inner.borrow_mut().sign_in.close(deadline);
        if let Some(session) = session {
            let work = handshake_backend_account::logout_before(deadline, &self.address, &session);
            if !runtime.block_on(work) {
                eprintln!("HSK_SHELL_BACKEND the log out was not confirmed before the window closed");
            }
        }
        runtime.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

/// What one [`Backend::drive`] found.
pub struct Driven {
    events: Vec<Event>,
    /// Somebody signed in or out, or the backend went away or came back.
    pub changed: bool,
    /// What the sign-in page shows is different.
    pub redraw: bool,
}

fn wait_for(stores: Vec<mpsc::Receiver<()>>, limit: Duration) {
    let deadline = Instant::now() + limit;
    for store in stores {
        let _ = store.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

fn base(address: SocketAddr) -> String {
    format!("http://{address}")
}

/// 64 hex digits, new for every window.
fn channel() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("Windows gave no random number: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

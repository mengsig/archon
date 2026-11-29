//! A scripted preview browser and a design-session fixture for the
//! design tests. The browser records what the service asked of it; nothing
//! here starts Chromium.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archon_core::aether_ids::AetherAgentId;
use archon_core::config::Config;
use archon_core::design::DesignSessionId;
use archon_core::id::QueueItemId;
use archon_core::protocol::{ClientKind, Reply, Request};
use archon_daemon::design::{BrowserFactory, FrameFeed, PreviewBrowser, StageEnd, WorktreeRef};
use archon_design_browser as adb;
use tokio::sync::{broadcast, mpsc, oneshot};

use super::{Harness, git};

/// What the fake browser was asked, in order.
#[derive(Debug, Default)]
pub struct Calls {
    pub navigated: Vec<String>,
    pub reloads: u32,
    pub viewports: Vec<adb::Viewport>,
    pub inputs: usize,
    /// Input batches the daemon reported lost: failed or refused before running.
    pub inputs_lost: u32,
    pub captures: Vec<(Option<adb::ClipRect>, f64)>,
    /// Navigations, reloads, settles, inputs and captures, in the order asked.
    pub ops: Vec<String>,
    pub screencasts_started: u32,
    pub screencasts_stopped: u32,
    pub closed: bool,
    pub terminated: bool,
    /// Files set on a file input, by its node.
    pub files_set: Vec<(i64, Vec<PathBuf>)>,
    /// Files dropped on the page.
    pub drops: Vec<Vec<PathBuf>>,
}

/// One scripted browser.
pub struct FakeBrowser {
    pub calls: Mutex<Calls>,
    events: broadcast::Sender<adb::BrowserEvent>,
    feed: Mutex<Option<mpsc::UnboundedSender<adb::Frame>>>,
    resolved: Mutex<Option<adb::Resolved>>,
    rss: Mutex<u64>,
    containment: Mutex<Option<String>>,
    /// The pictures the next captures return, first first; then the stock one.
    pictures: Mutex<std::collections::VecDeque<Vec<u8>>>,
    /// No selector matches anything on the page.
    no_elements: Mutex<bool>,
    load_error: Mutex<Option<adb::BrowserError>>,
    /// Every picture shows nothing.
    blank: Mutex<bool>,
    /// The query and fragment the page is at, kept until it navigates away.
    location: Mutex<Option<String>>,
    /// The `accept` of the file input under any drop point, if one is there.
    drop_accept: Mutex<Option<String>>,
    /// The dialog the page has open, until it is answered.
    dialog: Mutex<Option<adb::BrowserEvent>>,
    pid: u32,
}

impl FakeBrowser {
    /// The page is at `/` with this query or fragment.
    pub fn is_at(&self, location: &str) {
        assert!(location.starts_with('/'), "a location in the app");
        *self.location.lock().unwrap() = Some(location.into());
    }

    fn new(pid: u32) -> Self {
        Self {
            calls: Mutex::default(),
            events: broadcast::channel(64).0,
            feed: Mutex::default(),
            resolved: Mutex::default(),
            rss: Mutex::new(100 * 1024 * 1024),
            containment: Mutex::default(),
            pictures: Mutex::default(),
            no_elements: Mutex::default(),
            load_error: Mutex::default(),
            location: Mutex::default(),
            blank: Mutex::default(),
            drop_accept: Mutex::default(),
            dialog: Mutex::default(),
            pid,
        }
    }

    /// The page failed to load: the preview is down.
    pub fn fail_navigation(&self) {
        let _ = self.events.send(adb::BrowserEvent::NavigationFailed {
            url: "http://127.0.0.1/".into(),
            error: "connection refused".into(),
        });
    }

    /// The page crashed.
    pub fn crash(&self) {
        let _ = self.events.send(adb::BrowserEvent::Crashed);
    }

    pub fn stop_for_containment(&self) {
        let reason = "a document left the preview origin".to_owned();
        *self.containment.lock().unwrap() = Some(reason.clone());
        let _ = self
            .events
            .send(adb::BrowserEvent::ContainmentStopped { reason });
    }

    /// The page opened a file chooser for input `node`.
    pub fn open_file_chooser(&self, node: i64, multiple: bool) {
        self.open_file_chooser_accepting(node, multiple, ".edi");
    }

    /// The page opened a file chooser whose input accepts `accept`.
    pub fn open_file_chooser_accepting(&self, node: i64, multiple: bool, accept: &str) {
        let _ = self.events.send(adb::BrowserEvent::FileChooser {
            node,
            multiple,
            accept: accept.into(),
        });
    }

    /// The page opened a file chooser the browser could not offer.
    pub fn fail_file_chooser(&self, reason: &str) {
        let _ = self.events.send(adb::BrowserEvent::FileChooserFailed {
            reason: reason.into(),
        });
    }

    /// The page opened an alert saying `message`.
    pub fn open_alert(&self, message: &str) {
        let dialog = adb::BrowserEvent::Dialog {
            kind: "alert".into(),
            message: message.into(),
            default_prompt: None,
        };
        *self.dialog.lock().unwrap() = Some(dialog.clone());
        let _ = self.events.send(dialog);
    }

    /// The page opened a new tab for `url`.
    pub fn open_new_tab(&self, url: &str) {
        let _ = self
            .events
            .send(adb::BrowserEvent::NewTab { url: url.into() });
    }

    /// Push a frame to the screencast.
    pub fn frame(&self, seq: u64) {
        if let Some(feed) = self.feed.lock().unwrap().as_ref() {
            let _ = feed.send(adb::Frame {
                seq,
                jpeg: jpeg(8, 8),
                width: 8,
                height: 8,
            });
        }
    }

    /// What the next `resolve` answers.
    pub fn resolves_to(&self, resolved: adb::Resolved) {
        *self.resolved.lock().unwrap() = Some(resolved);
    }

    /// The pictures the next captures return, in order.
    pub fn captures_return(&self, pictures: impl IntoIterator<Item = Vec<u8>>) {
        *self.pictures.lock().unwrap() = pictures.into_iter().collect();
    }

    /// From now on no selector matches an element.
    pub fn finds_no_elements(&self) {
        *self.no_elements.lock().unwrap() = true;
    }

    /// From now on the page renders as one colour.
    pub fn renders_blank(&self) {
        *self.blank.lock().unwrap() = true;
    }

    pub fn fail_next_load(&self) {
        let prior = self
            .load_error
            .lock()
            .unwrap()
            .replace(adb::BrowserError::Protocol("scripted load failure".into()));
        assert!(prior.is_none());
    }

    fn op(&self, what: impl Into<String>) {
        self.calls.lock().unwrap().ops.push(what.into());
    }

    /// Drops land on a file input that accepts `accept`.
    pub fn drop_on_input_accepting(&self, accept: &str) {
        *self.drop_accept.lock().unwrap() = Some(accept.into());
    }

    pub fn set_rss(&self, bytes: u64) {
        *self.rss.lock().unwrap() = bytes;
    }

    pub fn calls<T>(&self, read: impl FnOnce(&Calls) -> T) -> T {
        read(&self.calls.lock().unwrap())
    }
}

struct Feed(mpsc::UnboundedReceiver<adb::Frame>);

#[async_trait::async_trait]
impl FrameFeed for Feed {
    async fn next(&mut self) -> Option<adb::Frame> {
        self.0.recv().await
    }
    fn ack(&mut self, _seq: u64) {}
}

#[async_trait::async_trait]
impl PreviewBrowser for FakeBrowser {
    fn containment_reason(&self) -> Option<String> {
        self.containment.lock().unwrap().clone()
    }

    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }
    fn started_at(&self) -> Option<u64> {
        Some(1_000)
    }
    async fn probe(&self, _url: &str) -> bool {
        true
    }

    async fn navigate(&self, url: &str) -> Result<(), adb::BrowserError> {
        self.calls.lock().unwrap().navigated.push(url.to_owned());
        self.op(format!("navigate {url}"));
        self.load_error.lock().unwrap().take().map_or(Ok(()), Err)
    }
    async fn reload(&self) -> Result<(), adb::BrowserError> {
        self.calls.lock().unwrap().reloads += 1;
        self.op("reload");
        self.load_error.lock().unwrap().take().map_or(Ok(()), Err)
    }
    async fn set_viewport(&self, viewport: adb::Viewport) -> Result<(), adb::BrowserError> {
        self.calls.lock().unwrap().viewports.push(viewport);
        Ok(())
    }
    async fn drop_files(&self, _: f64, _: f64, files: &[PathBuf]) -> Result<(), adb::BrowserError> {
        self.calls.lock().unwrap().drops.push(files.to_vec());
        Ok(())
    }
    async fn accept_at(&self, _: f64, _: f64) -> Result<Option<String>, adb::BrowserError> {
        Ok(self.drop_accept.lock().unwrap().clone())
    }
    async fn set_files(&self, node: i64, files: &[PathBuf]) -> Result<(), adb::BrowserError> {
        self.calls
            .lock()
            .unwrap()
            .files_set
            .push((node, files.to_vec()));
        Ok(())
    }
    async fn input(&self, events: &[adb::Input]) -> Result<(), adb::BrowserError> {
        self.calls.lock().unwrap().inputs += events.len();
        self.op(format!("input {}", events.len()));
        Ok(())
    }
    fn input_lost(&self) {
        self.calls.lock().unwrap().inputs_lost += 1;
    }
    async fn reconcile_input(&self) -> bool {
        true
    }
    async fn start_screencast(&self) -> Result<Box<dyn FrameFeed>, adb::BrowserError> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.feed.lock().unwrap() = Some(tx);
        self.calls.lock().unwrap().screencasts_started += 1;
        Ok(Box::new(Feed(rx)))
    }
    async fn stop_screencast(&self) -> Result<(), adb::BrowserError> {
        self.feed.lock().unwrap().take();
        self.calls.lock().unwrap().screencasts_stopped += 1;
        Ok(())
    }
    async fn is_blank(&self, _: (&str, &[u8])) -> Result<bool, adb::BrowserError> {
        Ok(*self.blank.lock().unwrap())
    }
    async fn capture(
        &self,
        clip: Option<adb::ClipRect>,
        dpr: f64,
    ) -> Result<adb::Picture, adb::BrowserError> {
        self.calls.lock().unwrap().captures.push((clip, dpr));
        self.op("capture");
        let page = self.calls.lock().unwrap().viewports.last().copied();
        let page = page.unwrap_or(adb::Viewport {
            width: 1440,
            height: 900,
            touch: false,
            dpr: 1.0,
        });
        let clip = clip.unwrap_or(adb::ClipRect {
            x: 0.0,
            y: 0.0,
            w: f64::from(page.width),
            h: f64::from(page.height),
        });
        let (w, h) = ((clip.w as u32).max(1), (clip.h as u32).max(1));
        // Unscripted, the picture has the size Chrome would give it.
        let scaled = |n: u32| (f64::from(n) * dpr).round() as u16;
        let bytes = self
            .pictures
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| jpeg(scaled(w), scaled(h)));
        let (width, height) = adb::jpeg_dims(&bytes).unwrap_or((16, 16));
        Ok(adb::Picture {
            mime: "image/jpeg",
            bytes,
            width,
            height,
            capture: adb::PictureCapture {
                viewport_w: page.width,
                viewport_h: page.height,
                device_scale_factor: page.dpr,
                mobile: page.touch,
                x: clip.x.max(0.0) as u32,
                y: clip.y.max(0.0) as u32,
                w,
                h,
                screenshot_scale: dpr,
            },
        })
    }
    async fn resolve(
        &self,
        x: f64,
        y: f64,
        _depth: i32,
    ) -> Result<adb::Resolved, adb::BrowserError> {
        let scripted = self.resolved.lock().unwrap().clone();
        Ok(scripted.unwrap_or_else(|| resolved_at("/", "button.save", x, y)))
    }
    async fn resolve_selector(
        &self,
        _selector: &str,
        _near: Option<adb::ClipRect>,
    ) -> Result<Option<adb::ClipRect>, adb::BrowserError> {
        if *self.no_elements.lock().unwrap() {
            return Ok(None);
        }
        Ok(Some(adb::ClipRect {
            x: 10.0,
            y: 10.0,
            w: 80.0,
            h: 24.0,
        }))
    }
    async fn current_path(&self) -> Result<String, adb::BrowserError> {
        Ok("/".into())
    }
    async fn current_location(&self) -> Result<String, adb::BrowserError> {
        // Scripted (a query, a redirect), else the path last navigated to.
        if let Some(location) = self.location.lock().unwrap().clone() {
            return Ok(location);
        }
        let last = self.calls.lock().unwrap().navigated.last().cloned();
        let path = last.and_then(|url| url.splitn(4, '/').nth(3).map(|p| format!("/{p}")));
        Ok(path.unwrap_or("/".into()))
    }
    async fn wait_network_idle(&self, _: Duration, _: Duration) -> Result<bool, adb::BrowserError> {
        self.op("settle");
        Ok(true)
    }
    fn latest_seq(&self) -> u64 {
        0
    }
    async fn frame_changed_within(&self, _since_seq: u64, _max: Duration) -> bool {
        true
    }
    async fn answer_dialog(&self, _: bool, _: Option<String>) -> Result<(), adb::BrowserError> {
        self.dialog.lock().unwrap().take();
        Ok(())
    }
    fn open_dialog(&self) -> Option<adb::BrowserEvent> {
        self.dialog.lock().unwrap().clone()
    }
    fn events(&self) -> broadcast::Receiver<adb::BrowserEvent> {
        self.events.subscribe()
    }
    fn rss_bytes(&self) -> Option<u64> {
        Some(*self.rss.lock().unwrap())
    }
    fn terminate(&self) -> std::io::Result<()> {
        self.calls.lock().unwrap().terminated = true;
        Ok(())
    }
    async fn close(&self) {
        self.calls.lock().unwrap().closed = true;
    }
}

/// An element the fake resolves a point to.
pub fn resolved_at(path: &str, selector: &str, x: f64, y: f64) -> adb::Resolved {
    adb::Resolved {
        path: path.into(),
        selector: Some(selector.into()),
        role_name: Some("button \"Save\"".into()),
        component: None,
        x,
        y,
        w: 80.0,
        h: 24.0,
        styles: Default::default(),
        label: "button \"Save\"".into(),
    }
}

/// A small valid JPEG header (SOI, a SOF0 with the size, EOI): enough for
/// the daemon's dimension and magic-byte checks.
pub fn jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    bytes.extend(height.to_be_bytes());
    bytes.extend(width.to_be_bytes());
    bytes.extend([0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
    bytes.extend([0xFF, 0xD9]);
    bytes
}

/// Hands out [`FakeBrowser`]s and records every launch.
#[derive(Default)]
pub struct FakeFactory {
    pub launches: Mutex<Vec<adb::LaunchSpec>>,
    pub browsers: Mutex<Vec<Arc<FakeBrowser>>>,
    /// The next launch fails with this error.
    pub fail: Mutex<Option<adb::BrowserError>>,
    /// No Chromium on the host.
    pub missing: Mutex<bool>,
    pub initial_rss: Mutex<Option<u64>>,
    after_registration: Mutex<Option<oneshot::Receiver<()>>>,
    pub fail_initial_navigation: Mutex<bool>,
    /// Every launch takes this long.
    pub delay: Mutex<std::time::Duration>,
    /// The stack check refuses every preview with this reason.
    pub stack_down: Mutex<Option<String>>,
    /// The recipe each stack check was given, in order.
    pub checked_recipes: Mutex<Vec<Option<archon_core::design::recipe::PreviewRecipe>>>,
    /// The next stack check says it was reached, then waits to be resumed.
    stack_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl FakeFactory {
    pub fn browser(&self, n: usize) -> Arc<FakeBrowser> {
        self.browsers.lock().unwrap()[n].clone()
    }

    pub fn pause_next_launch(&self) -> oneshot::Sender<()> {
        let (resume, paused) = oneshot::channel();
        assert!(
            self.after_registration
                .lock()
                .unwrap()
                .replace(paused)
                .is_none()
        );
        resume
    }

    /// Hold the next stack check: the first channel fires when it is
    /// reached, and it goes on once the second is sent.
    pub fn pause_next_stack_check(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached_tx, reached) = oneshot::channel();
        let (resume, resume_rx) = oneshot::channel();
        let gate = self
            .stack_gate
            .lock()
            .unwrap()
            .replace((reached_tx, resume_rx));
        assert!(gate.is_none(), "one held stack check at a time");
        (reached, resume)
    }

    pub fn launched(&self) -> usize {
        self.launches.lock().unwrap().len()
    }
}

#[derive(Debug)]
struct FixtureServer;

#[async_trait::async_trait]
impl adb::UpstreamGuard for FixtureServer {
    async fn verify_peer(&self, _peer: &tokio::net::TcpStream) -> Result<(), adb::BrowserError> {
        Err(adb::BrowserError::Protocol(
            "the fixture has no network server".into(),
        ))
    }
}

#[async_trait::async_trait]
impl BrowserFactory for FakeFactory {
    async fn verify_server(
        &self,
        _worktree: &Path,
        _url: &str,
    ) -> Result<Arc<dyn adb::UpstreamGuard>, archon_core::error::ArchonError> {
        Ok(Arc::new(FixtureServer))
    }

    async fn check_stack(
        &self,
        _url: &str,
        recipe: Option<&archon_core::design::recipe::PreviewRecipe>,
    ) -> Result<(), archon_core::error::ArchonError> {
        self.checked_recipes.lock().unwrap().push(recipe.cloned());
        let gate = self.stack_gate.lock().unwrap().take();
        if let Some((reached, resume)) = gate {
            reached.send(()).expect("the test waits for the check");
            resume.await.expect("the test resumes the check");
        }
        match self.stack_down.lock().unwrap().clone() {
            Some(reason) => Err(archon_core::error::ArchonError::Invalid(reason)),
            None => Ok(()),
        }
    }

    fn binary(&self, _configured: Option<&Path>) -> Result<PathBuf, adb::BrowserError> {
        if *self.missing.lock().unwrap() {
            return Err(adb::BrowserError::NotFound {
                hint: "install chromium".into(),
            });
        }
        Ok(PathBuf::from("/usr/bin/fake-chromium"))
    }

    async fn launch(
        &self,
        spec: adb::LaunchSpec,
        registration: &archon_daemon::design::BrowserRegistration<'_>,
    ) -> Result<Arc<dyn PreviewBrowser>, adb::BrowserError> {
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Some(error) = self.fail.lock().unwrap().take() {
            return Err(error);
        }
        let pid = {
            let mut launches = self.launches.lock().unwrap();
            launches.push(spec);
            40_000 + launches.len() as u32
        };
        registration.record(pid, 1_000).await?;
        let browser = Arc::new(FakeBrowser::new(pid));
        if let Some(rss) = *self.initial_rss.lock().unwrap() {
            browser.set_rss(rss);
        }
        if std::mem::take(&mut *self.fail_initial_navigation.lock().unwrap()) {
            browser.fail_next_load();
        }
        self.browsers.lock().unwrap().push(browser.clone());
        let paused = self.after_registration.lock().unwrap().take();
        if let Some(resume) = paused {
            resume.await.map_err(|_| adb::BrowserError::Closed)?;
        }
        Ok(browser)
    }
}

/// A config with design sessions on.
pub fn design_config() -> Config {
    let mut config = Config::default();
    config.review.auto_repair = false;
    config.design.enabled = true;
    config
}

/// A running design stage: item, session, worktree and the fake browser factory.
pub struct Fixture {
    pub h: Harness,
    pub factory: Arc<FakeFactory>,
    pub item: QueueItemId,
    pub session: DesignSessionId,
    pub agent: AetherAgentId,
    pub worktree: WorktreeRef,
    pub run: archon_core::id::PipelineRunId,
    pub stage_id: String,
    pub attempt: u32,
}

/// The preview URL every fixture session reports.
pub const PREVIEW: &str = "http://127.0.0.1:5173/";

pub async fn enqueue_live(h: &Harness, title: &str) -> archon_core::queue::QueueItem {
    let mut request =
        super::enqueue_request(super::REPO_NAME, super::PIPELINE, title, super::plan());
    request.autonomy.proposal = Some(archon_core::autonomy::ProposalMode::Live);
    match h
        .cli(Request::Enqueue(request))
        .await
        .expect("enqueue live item")
    {
        Reply::Item(item) => item,
        other => panic!("enqueue replied {other:?}"),
    }
}

impl Fixture {
    pub async fn new() -> Self {
        Self::with(design_config()).await
    }

    pub async fn with(config: Config) -> Self {
        let fixture = Self::with_preview(config).await;
        // The browser starts lazily, when the operator first looks (a
        // subscribe or a capture); a reload is the same first look.
        fixture
            .operator(Request::DesignReload {
                session: fixture.session.clone(),
            })
            .await
            .expect("the operator's first look");
        fixture
    }

    pub async fn with_preview(config: Config) -> Self {
        let h = Harness::with_config(config).await;
        let factory = Arc::new(FakeFactory::default());
        h.ctx.design.set_factory(factory.clone());
        let item = enqueue_live(&h, "design the save button").await;
        h.dispatch().await;
        let run = h.run(&item.id).await;
        // The dispatched stage's own agent, which the fake backend knows.
        let stage = h.running().await.remove(0);
        let agent = stage
            .aether_agent
            .clone()
            .expect("a running stage has an agent");
        let worktree = add_worktree(&h.repo, h.dir.path(), "design-1");
        let stage_id = stage.stage_id.clone();
        let session = h
            .ctx
            .design
            .stage_started(
                &h.ctx,
                &item.id,
                &run.id,
                &stage_id,
                stage.attempt,
                &agent,
                worktree.clone(),
            )
            .await
            .expect("session starts");
        let fixture = Self {
            h,
            factory,
            item: item.id,
            session,
            agent,
            worktree,
            run: run.id,
            stage_id,
            attempt: stage.attempt,
        };
        // The agent's first preview report makes the session live, as the
        // design stage's agent does once its dev server answers.
        fixture
            .as_agent(Request::DesignPreview {
                url: PREVIEW.into(),
                recipe: None,
                caller: Some(fixture.agent.clone()),
            })
            .await
            .expect("preview reported");
        fixture
    }

    /// A request as the operator's own client sends it.
    pub async fn operator(
        &self,
        request: Request,
    ) -> Result<Reply, archon_core::error::ArchonError> {
        self.h.cli(request).await
    }

    /// A request as an observer (the web client) sends it.
    pub async fn observer(
        &self,
        request: Request,
    ) -> Result<Reply, archon_core::error::ArchonError> {
        Box::pin(archon_daemon::handlers::handle(
            &self.h.ctx,
            ClientKind::ArchonWeb,
            request,
        ))
        .await
    }

    /// A request as the design stage's agent sends it through MCP.
    pub async fn as_agent(
        &self,
        request: Request,
    ) -> Result<Reply, archon_core::error::ArchonError> {
        Box::pin(archon_daemon::handlers::handle(
            &self.h.ctx,
            ClientKind::ArchonMcp,
            request,
        ))
        .await
    }

    /// Commit a file in the worktree; returns the new HEAD.
    pub fn commit(&self, file: &str, body: &str, message: &str) -> String {
        std::fs::write(self.worktree.worktree.join(file), body).expect("write");
        git(&self.worktree.worktree, &["add", "."]);
        git(
            &self.worktree.worktree,
            &["commit", "--quiet", "-m", message],
        );
        self.head()
    }

    pub fn head(&self) -> String {
        git(&self.worktree.worktree, &["rev-parse", "HEAD"])
            .trim()
            .to_owned()
    }

    pub async fn end(&self, how: StageEnd) {
        self.h
            .ctx
            .design
            .stage_settled(&self.h.ctx, &self.run, &self.stage_id, self.attempt, how)
            .await
            .expect("stage settled");
    }
}

/// A linked worktree of `repo` on a new branch.
pub fn add_worktree(repo: &Path, under: &Path, name: &str) -> WorktreeRef {
    let worktree = under.join(name);
    let branch = format!("archon/{name}");
    git(
        repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            &branch,
            worktree.to_str().unwrap(),
        ],
    );
    git(&worktree, &["config", "user.name", "Archon Test"]);
    git(&worktree, &["config", "user.email", "test@archon.invalid"]);
    git(&worktree, &["config", "commit.gpgsign", "false"]);
    WorktreeRef {
        repo: repo.to_owned(),
        worktree,
        branch,
    }
}

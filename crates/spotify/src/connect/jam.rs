//! Jam invites, membership, and Dealer notifications.

use http::StatusCode;

use super::Worker;
use crate::{auth::sign_in_error, session::Session};
use music::connect::{Event, Invite, Jam, JamMember, Mode};
use spotifyapis::dealer::Message;
use spotifyapis::proto::social_connect::{SessionUpdate, SessionUpdateReason, SocialSession};

/// Base URL for shareable Jam invites.
pub(crate) const INVITE: &str = "https://open.spotify.com/socialsession/";

impl Worker {
    /// The device a Jam plays on: this app while it is listed as a device, or the paired Soloist
    /// player while that plays instead. `None` while neither is ready.
    fn jam_device(&self) -> Option<String> {
        if !self.dealer_ready() {
            return None;
        }
        match self.mode {
            Mode::Publish => Some(self.session.device_id().to_owned()),
            Mode::Observe if self.soloist_ready => self.soloist_device.clone(),
            Mode::Observe | Mode::Off => None,
        }
    }

    /// Joins the linked Jam and lets Spotify transfer playback to the Jam's device.
    pub(super) async fn join(&mut self, link: &str) {
        let Some(device) = self.jam_device() else {
            return self.jam_failed("cannot join a jam without a device to play it");
        };
        let Some(token) = jam_token(link).await else {
            return self.jam_failed("no jam token in the link");
        };
        let connection = self.session.connection_id();
        let result = self
            .session
            .api()
            .join_jam(&token, &device, &connection)
            .await;
        self.resume = None;
        self.enter_jam(result);
        if matches!(self.jam, Some(Some(_))) {
            remember_jam(&token);
        }
    }

    /// After a restart, rejoins the Jam that was left running so that the player plays it again.
    pub(super) async fn resume_jam(&mut self) {
        if self.resume.is_none() || !matches!(self.jam, Some(None)) {
            return;
        }
        let Some(device) = self.jam_device() else {
            return;
        };
        let Some(token) = self.resume.take() else {
            return;
        };
        log::debug!("connect: rejoining the jam from before the restart");
        let connection = self.session.connection_id();
        let result = self
            .session
            .api()
            .join_jam(&token, &device, &connection)
            .await;
        if let Err(error) = &result {
            log::warn!("connect: cannot rejoin the earlier jam: {error}");
            forget_jam();
            return;
        }
        if matches!(result, Ok(None)) {
            forget_jam();
        }
        self.enter_jam(result);
    }

    /// Starts one bootstrap read while the worker keeps processing Dealer updates.
    pub(super) fn begin_jam_read(&mut self) {
        if self.jam.is_none() && self.jam_read.is_none() {
            let session = self.session.clone();
            self.jam_read = Some(Box::pin(
                async move { Self::current_session(&session).await },
            ));
        }
    }

    pub(super) fn finish_jam_read(&mut self, read: anyhow::Result<Option<Read>>) {
        self.jam_read = None;
        match read {
            Ok(read) => {
                let read = read.filter(|read| self.ended_jam.as_deref() != Some(read.id.as_str()));
                self.set_jam(read);
            }
            Err(error) => log::warn!("connect: cannot read the jam: {error}"),
        }
    }

    /// Reuses any bootstrap read when a membership action needs the session ID immediately.
    async fn ensure_jam(&mut self) -> anyhow::Result<()> {
        if self.jam.is_none() {
            let read = match self.jam_read.take() {
                Some(read) => read.await?,
                None => Self::current_session(&self.session).await?,
            };
            self.set_jam(read);
        }
        Ok(())
    }

    /// Reads current membership, treating HTTP 404 as no active Jam.
    async fn current_session(session: &Session) -> anyhow::Result<Option<Read>> {
        match session
            .api()
            .current_jam(&session.connection_id())
            .await
            .map_err(sign_in_error)
        {
            Ok(Some(read)) => Ok(Some(read_social(read, session.username()))),
            Ok(None) => Err(anyhow::anyhow!("the jam answer cannot be read")),
            Err(error) if spotifyapis::http_status(&error) == Some(StatusCode::NOT_FOUND) => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Reports invite details without joining.
    pub(super) async fn peek(&mut self, link: &str) {
        if self.mode != Mode::Off && !self.dealer_ready() && self.dealer.is_some() {
            self.held = Some(link.to_owned());
            return;
        }
        let found = self.peeked(link).await;
        self.out.send(Event::Invite(found)).ok();
    }

    async fn peeked(&mut self, link: &str) -> Option<Invite> {
        if self.jam_device().is_none() {
            log::warn!("connect: cannot look up a jam without a device to play it");
            return None;
        }
        let Some(token) = jam_token(link).await else {
            log::warn!("connect: no jam token in the link");
            return None;
        };
        let session = self
            .session
            .api()
            .jam_invite(&token, &self.session.connection_id())
            .await
            .inspect_err(|error| log::warn!("connect: cannot look up the jam: {error}"))
            .ok()??;
        Some(Invite {
            link: format!("{INVITE}{token}"),
            jam: read_social(session, self.session.username()).jam,
        })
    }

    /// Starts or resumes a Jam and reports its invite in `Event::Jam`.
    pub(super) async fn start_jam(&mut self) {
        let Some(device) = self.jam_device() else {
            return self.jam_failed("cannot start a jam without a device to play it");
        };
        let result = self
            .session
            .api()
            .start_jam(&device, &self.session.connection_id())
            .await;
        self.enter_jam(result);
        if let Some(Some(read)) = &self.jam
            && let Some(token) = read.jam.link.as_deref().and_then(token_in)
        {
            remember_jam(&token);
        }
    }

    fn jam_failed(&self, problem: &str) {
        log::warn!("connect: {problem}");
        self.out.send(Event::JamFailed).ok();
    }

    /// Applies a start or join response, leaving empty responses for Dealer to complete.
    fn enter_jam(&mut self, result: anyhow::Result<Option<SocialSession>>) {
        match result.map_err(sign_in_error) {
            Ok(Some(read)) => {
                let read = read_social(read, self.session.username());
                if self.ended_jam.as_deref() == Some(read.id.as_str()) {
                    self.ended_jam = None;
                }
                self.set_jam(Some(read));
            }
            Ok(None) => {}
            Err(error) => {
                log::warn!("connect: cannot start or join the jam: {error}");
                self.out.send(Event::JamFailed).ok();
            }
        }
    }

    /// Ends a hosted Jam or leaves a guest Jam once membership is known.
    pub(super) async fn leave(&mut self) {
        let Some(device) = self.jam_device() else {
            self.out.send(Event::LeaveFailed).ok();
            return;
        };
        if let Err(error) = self.ensure_jam().await {
            log::warn!("connect: cannot read the jam to leave it: {error}");
            self.refresh_after_leave_failure();
            return;
        }
        if matches!(self.jam, Some(None)) {
            self.out.send(Event::Jam(None)).ok();
            return;
        }
        let Some(read) = self
            .jam
            .as_ref()
            .and_then(Option::as_ref)
            .filter(|read| is_path_id(&read.id, "_-"))
        else {
            self.refresh_after_leave_failure();
            return;
        };
        let connection = self.session.connection_id();
        let id = read.id.clone();
        match self
            .session
            .api()
            .leave_jam(&read.id, read.jam.owner, &device, &connection)
            .await
            .map_err(sign_in_error)
        {
            Ok(_) => {
                log::debug!("connect: left or ended jam {id}");
                self.ended_jam = Some(id);
                self.resume = None;
                forget_jam();
                self.set_jam(None);
            }
            Err(error) => {
                log::warn!("connect: cannot leave the jam: {error}");
                self.refresh_after_leave_failure();
            }
        }
    }

    fn refresh_after_leave_failure(&mut self) {
        self.jam = None;
        self.out.send(Event::LeaveFailed).ok();
        self.begin_jam_read();
    }

    /// Removes a member as host and reports the updated roster immediately.
    pub(super) async fn kick(&mut self, member: &str) {
        let Some(device) = self.jam_device() else {
            return;
        };
        // Validate the member ID before putting it in the URL path.
        if !is_path_id(member, "._-") {
            return log::warn!("connect: not a member id to remove");
        }
        if let Err(error) = self.ensure_jam().await {
            return log::warn!("connect: cannot read the jam to remove from: {error}");
        }
        let Some(id) = self
            .jam
            .as_ref()
            .and_then(Option::as_ref)
            .filter(|read| read.jam.owner && is_path_id(&read.id, "_-"))
            .map(|read| read.id.as_str())
        else {
            return log::warn!("connect: only the owner of a jam can remove a member");
        };
        let connection = self.session.connection_id();
        let answer = self
            .session
            .api()
            .kick_jam_member(id, member, &device, &connection)
            .await
            .map_err(sign_in_error);
        match answer {
            Ok(_) => {
                if let Some(Some(read)) = &mut self.jam {
                    read.jam.members.retain(|entry| entry.id != member);
                    self.out.send(Event::Jam(Some(read.jam.clone()))).ok();
                }
            }
            Err(error) => {
                self.jam = None;
                log::warn!("connect: cannot remove the member: {error}");
            }
        }
    }

    /// Handles the JSON notifications that Dealer sends for Jam.
    pub(super) fn jam_update(&mut self, message: Message) {
        let update: anyhow::Result<SessionUpdate> = message.decode_json();
        let Ok(update) = update else {
            return log::warn!("connect: unreadable jam update");
        };
        let ended = matches!(
            update.reason,
            SessionUpdateReason::SessionDeleted
                | SessionUpdateReason::YouLeft
                | SessionUpdateReason::YouWereKicked
        );
        let session = update
            .session
            .filter(|session| !session.session_id.is_empty());
        log::debug!(
            "connect: jam update {:?} for {:?}, owner {:?}, {} member(s)",
            update.reason,
            session.as_ref().map(|session| session.session_id.as_str()),
            session.as_ref().map(|session| session.is_session_owner),
            session
                .as_ref()
                .map_or(0, |session| session.session_members.len()),
        );
        if session
            .as_ref()
            .is_some_and(|session| self.ended_jam.as_deref() == Some(session.session_id.as_str()))
        {
            return log::debug!("connect: ignoring an update about the jam just left");
        }
        if ended {
            let current = self.jam.as_ref().and_then(Option::as_ref);
            if session
                .as_ref()
                .zip(current)
                .is_none_or(|(ended, current)| ended.session_id == current.id)
            {
                self.resume = None;
                forget_jam();
                self.set_jam(None);
            }
        } else if let Some(session) = session {
            self.set_jam(Some(read_social(session, self.session.username())));
        }
    }

    pub(super) fn reset_jam(&mut self) {
        self.jam = None;
        self.jam_read = None;
        self.ended_jam = None;
    }

    /// Records the latest Jam snapshot for actions that need its ID or owner.
    fn set_jam(&mut self, read: Option<Read>) {
        self.jam_read = None;
        if self.jam.as_ref() == Some(&read) {
            return;
        }
        let jam = read.as_ref().map(|read| read.jam.clone());
        log::debug!(
            "connect: jam is now {}",
            match &read {
                Some(read) => format!(
                    "{} (owner {}, {} member(s))",
                    read.id,
                    read.jam.owner,
                    read.jam.members.len()
                ),
                None => "none".to_owned(),
            }
        );
        self.jam = Some(read);
        self.out.send(Event::Jam(jam)).ok();
    }
}

/// Extracts a Jam token, fetching only HTTPS `spotify.link` short links.
async fn jam_token(link: &str) -> Option<String> {
    let link = link.trim();
    let short = music::link::address(link)
        .is_some_and(|url| url.scheme() == "https" && url.host_str() == Some("spotify.link"));
    if !short {
        return token_in(link);
    }
    // Short links can carry the token in the page body.
    let followed = music::link::follow(link).await?;
    token_in(&followed.address).or_else(|| token_in(&followed.page))
}

/// Extracts a path-safe token from an invite or join URL.
fn token_in(text: &str) -> Option<String> {
    let rest = ["socialsession/", "sessions/join/"]
        .into_iter()
        .find_map(|marker| text.split(marker).nth(1))?;
    let token = rest.split(|c: char| !c.is_ascii_alphanumeric()).next()?;
    (!token.is_empty()).then(|| token.to_owned())
}

/// Converts Spotify's app-only join address into a shareable invite.
fn invite(url: &str) -> Option<String> {
    match token_in(url) {
        Some(token) => Some(format!("{INVITE}{token}")),
        None => url.starts_with("https://").then(|| url.to_owned()),
    }
}

/// Jam details and the session ID needed for membership changes.
#[derive(PartialEq, Eq)]
pub(super) struct Read {
    jam: Jam,
    id: String,
}

/// Converts one decoded session, retaining owner-only invite links.
fn read_social(session: SocialSession, own: &str) -> Read {
    let link = session
        .is_session_owner
        .then(|| invite(&session.join_session_url))
        .flatten();
    let owner = &session.session_owner_id;
    let mut members: Vec<_> = session
        .session_members
        .into_iter()
        .filter_map(|member| {
            let id = [member.id, member.username.clone()]
                .into_iter()
                .find(|id| !id.is_empty())?;
            let image = if member.image_url.is_empty() {
                member.large_image_url
            } else {
                member.image_url
            };
            Some(JamMember {
                host: !owner.is_empty() && (id == *owner || member.username == *owner),
                you: id == own || member.username == own,
                name: [member.display_name, member.username.clone()]
                    .into_iter()
                    .find(|name| !name.is_empty())
                    .unwrap_or_else(|| id.clone()),
                image: match image.strip_prefix("spotify:image:") {
                    Some(id) => Some(format!("https://i.scdn.co/image/{id}")),
                    None => image.starts_with("https://").then_some(image),
                },
                username: member.username,
                id,
            })
        })
        .collect();
    if session.is_session_owner
        && !members.iter().any(|member| member.host)
        && let Some(you) = members.iter_mut().find(|member| member.you)
    {
        you.host = true;
    }
    Read {
        jam: Jam {
            members,
            owner: session.is_session_owner,
            link,
        },
        id: session.session_id,
    }
}

/// Checks that a nonempty ID contains only allowed URL path characters.
fn is_path_id(id: &str, extra: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// Where the token of the Jam in progress is kept, so a restart can rejoin it.
fn resume_file() -> Option<std::path::PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join("sonora-last-jam"))
}

/// The token of the Jam that was in progress when this app last ran.
pub(super) fn load_resume() -> Option<String> {
    let token = std::fs::read_to_string(resume_file()?).ok()?;
    let token = token.trim();
    (!token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| token.to_owned())
}

fn remember_jam(token: &str) {
    if let Some(file) = resume_file()
        && let Err(error) = std::fs::write(file, token)
    {
        log::warn!("connect: cannot remember the jam for a restart: {error}");
    }
}

fn forget_jam() {
    if let Some(file) = resume_file() {
        std::fs::remove_file(file).ok();
    }
}

//! Requests and their way through the approval chain.

use std::collections::BTreeSet;

use anyhow::Result;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::auth::{Permission, User};
use super::db::{Kind, Online, RequestRow, RequestStatus, Storage};
use super::error::{bad, conflict, forbidden, not_found};
use super::titles::Adding;
use super::{Claimed, Manager};
use crate::catalog::unix_now;

#[derive(Debug, Deserialize)]
pub struct NewRequest {
    pub kind: Kind,
    pub tmdb: u64,
    /// Seasons of a show; None = all, future ones included.
    #[serde(default)]
    pub seasons: Option<Vec<u32>>,
    #[serde(default)]
    pub storage: Option<Storage>,
}

#[derive(Debug, Serialize)]
pub struct Approval {
    pub step: u32,
    pub user: Option<String>,
    pub approved: bool,
    pub note: Option<String>,
    pub at: u64,
}

/// The part of a title somebody has a say in.
#[derive(Debug, PartialEq)]
pub enum Asked {
    Everything,
    Seasons(BTreeSet<u32>),
}

impl Asked {
    pub fn covers(&self, season: u32) -> bool {
        match self {
            Self::Everything => true,
            Self::Seasons(s) => s.contains(&season),
        }
    }

    pub fn nothing(&self) -> bool {
        matches!(self, Self::Seasons(s) if s.is_empty())
    }
}

impl Manager {
    pub fn request(&self, id: i64) -> Result<RequestRow> {
        self.db
            .one(
                "SELECT * FROM requests WHERE id = ?",
                [id],
                RequestRow::read,
            )?
            .ok_or_else(|| not_found("request"))
    }

    pub async fn create_request(&self, user: &User, new: NewRequest) -> Result<RequestRow> {
        let Some(user_id) = user.row_id() else {
            return Err(bad("the API key can't make requests; sign in as someone"));
        };
        user.need(match new.kind {
            Kind::Movie => Permission::RequestMovies,
            Kind::Tv => Permission::RequestTv,
        })?;
        let default = self.settings().requests.default_storage;
        let storage = match new.storage {
            Some(s) if s != default && !user.can(Permission::ChooseStorage) => {
                return Err(forbidden(
                    "your role can't choose between online and local titles",
                ));
            }
            s => s.unwrap_or(default),
        };
        // Metadata first: nothing is saved when it fails.
        let details = self
            .meta
            .details(&self.settings().metadata, new.kind, new.tmdb)
            .await
            .map_err(super::error::upstream)?;
        let mut seasons = match new.kind {
            Kind::Movie => None,
            Kind::Tv => new.seasons,
        };
        if let Some(s) = &mut seasons {
            s.sort_unstable();
            s.dedup();
            if s.is_empty() {
                return Err(bad("pick at least one season"));
            }
            if let Some(n) = s
                .iter()
                .find(|n| !details.seasons.iter().any(|d| d.number == **n))
            {
                return Err(bad(format!("there is no season {n}")));
            }
        }
        let count = seasons.as_ref().map_or(details.seasons.len(), Vec::len) as u32;
        let c = &details.card;
        let id = {
            // Two at once must not both pass.
            let _one = self.requesting.lock().unwrap_or_else(|e| e.into_inner());
            self.check_new(new.kind, new.tmdb, seasons.as_deref(), storage)?;
            self.check_quota(user, new.kind, count)?;
            let conn = self.db.conn();
            conn.execute(
                "INSERT INTO requests (user_id, kind, tmdb, name, year, poster, seasons,
                   season_count, storage, created) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    user_id,
                    new.kind,
                    new.tmdb,
                    c.name,
                    c.year,
                    c.poster,
                    seasons.map(|s| serde_json::to_string(&s)).transpose()?,
                    count,
                    storage,
                    unix_now()
                ],
            )?;
            conn.last_insert_rowid()
        };
        let r = self.request(id)?;
        let approved = if user.can(Permission::AutoApprove) {
            let _claim = Claimed::new(&self.busy.decide, id);
            self.fulfil(&r)
                .await
                .inspect_err(|e| {
                    // It can still be approved by hand.
                    tracing::warn!("auto-approving {}: {e:#}", r.name);
                })
                .is_ok()
        } else {
            false
        };
        if approved {
            self.announce_as(
                "request_approved",
                Some(user_id),
                None,
                &label(&r),
                &format!("requested by {}, approved automatically", user.username),
            );
        } else {
            self.announce_as(
                "request_pending",
                Some(user_id),
                None,
                &label(&r),
                &format!("requested by {}, waiting for approval", user.username),
            );
        }
        self.request(id)
    }

    /// Refuse what is already requested or in the library.
    fn check_new(
        &self,
        kind: Kind,
        tmdb: u64,
        seasons: Option<&[u32]>,
        storage: Storage,
    ) -> Result<()> {
        let pending = self.db.list(
            "SELECT * FROM requests WHERE kind = ? AND tmdb = ? AND status = 'pending'",
            params![kind, tmdb],
            RequestRow::read,
        )?;
        for p in &pending {
            let overlaps = match (&p.seasons, seasons) {
                (Some(a), Some(b)) => b.iter().any(|n| a.contains(n)),
                _ => true,
            };
            if overlaps {
                return Err(conflict(
                    "this is already requested and waiting for approval",
                ));
            }
        }
        let Some(t) = self.db.title_by_tmdb(kind, tmdb)? else {
            return Ok(());
        };
        let items = self.db.title_items(t.id)?;
        // Asking for a local copy of an online title is something new.
        let covered = |season: u32| {
            let mut of = items.iter().filter(|i| i.season == season).peekable();
            of.peek().is_some()
                && of.all(|i| storage == Storage::Online || i.storage == Storage::Local)
        };
        let nothing_new = match (kind, seasons) {
            (Kind::Movie, _) => covered(0),
            (Kind::Tv, Some(s)) => s.iter().all(|n| covered(*n)),
            (Kind::Tv, None) => {
                t.all_seasons && (storage == Storage::Online || t.storage == Storage::Local)
            }
        };
        if nothing_new {
            return Err(conflict("this is already in the library"));
        }
        Ok(())
    }

    fn check_quota(&self, user: &User, kind: Kind, seasons: u32) -> Result<()> {
        let role = &user.role;
        let (limit, what, sum, new) = match kind {
            Kind::Movie => (role.movie_quota, "movies", "COUNT(*)", 1),
            Kind::Tv => (
                role.season_quota,
                "seasons",
                "COALESCE(SUM(season_count), 0)",
                seasons,
            ),
        };
        if limit == 0 || user.can(Permission::Admin) {
            return Ok(());
        }
        let since = unix_now().saturating_sub(u64::from(role.quota_days) * 86_400);
        let used = self.db.count(
            &format!(
                "SELECT {sum} FROM requests
                 WHERE user_id = ? AND kind = ? AND created > ? AND status <> 'denied'"
            ),
            params![user.id, kind, since],
        )?;
        if used + u64::from(new) > u64::from(limit) {
            return Err(forbidden(format!(
                "your limit is {limit} {what} every {} days, and you requested {used} already",
                role.quota_days
            )));
        }
        Ok(())
    }

    /// Whether `user` may decide on `r` now.
    pub fn may_decide(&self, user: &User, r: &RequestRow) -> bool {
        if r.status != RequestStatus::Pending {
            return false;
        }
        if user.can(Permission::Admin) {
            return true;
        }
        // Nobody approves their own wishes, unless they never had to ask.
        if r.user_id == user.id && !user.can(Permission::AutoApprove) {
            return false;
        }
        match self.chain().get(r.step as usize) {
            Some(role) => user.role.id == *role,
            None => user.can(Permission::ApproveRequests),
        }
    }

    /// The approval chain, without roles deleted since.
    pub(super) fn chain(&self) -> Vec<i64> {
        let mut chain = self.settings().requests.approval_chain.clone();
        if let Ok(roles) = super::auth::roles(&self.db) {
            chain.retain(|id| roles.iter().any(|r| r.id == *id));
        }
        chain
    }

    /// Who approves each step, by name.
    pub fn chain_names(&self) -> Result<Vec<String>> {
        let roles = super::auth::roles(&self.db)?;
        Ok(self
            .chain()
            .iter()
            .filter_map(|id| roles.iter().find(|r| r.id == *id))
            .map(|r| r.name.clone())
            .collect())
    }

    /// Steps a request takes.
    pub fn steps(&self) -> u32 {
        self.chain().len().max(1) as u32
    }

    pub async fn decide(
        &self,
        user: &User,
        id: i64,
        approve: bool,
        note: Option<&str>,
        storage: Option<Storage>,
    ) -> Result<RequestRow> {
        // Approving takes a moment; nobody else decides meanwhile.
        let Some(_claim) = Claimed::new(&self.busy.decide, id) else {
            return Err(conflict("someone is deciding on this request right now"));
        };
        let mut r = self.request(id)?;
        if r.status != RequestStatus::Pending {
            return Err(conflict("someone already decided on this request"));
        }
        if !self.may_decide(user, &r) {
            return Err(forbidden("this request isn't waiting for you"));
        }
        if let Some(s) = storage
            && s != r.storage
        {
            user.need(Permission::ChooseStorage)?;
            self.db.exec(
                "UPDATE requests SET storage = ? WHERE id = ?",
                params![s, id],
            )?;
            r.storage = s;
        }
        // An admin's approval settles it; others take one step.
        let last = r.step + 1 >= self.steps() || user.can(Permission::Admin);
        if approve && last {
            self.fulfil(&r).await?;
        }
        let note = note.map(str::trim).filter(|n| !n.is_empty());
        self.db.exec(
            "INSERT INTO approvals (request_id, step, user_id, approved, note, at)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![id, r.step, user.row_id(), approve, note, unix_now()],
        )?;
        let because = note.map(|n| format!(": {n}")).unwrap_or_default();
        if !approve {
            self.db.exec(
                "UPDATE requests SET status = 'denied', decided = ? WHERE id = ? AND status = 'pending'",
                params![unix_now(), id],
            )?;
            let text = format!("denied by {}{because}", user.username);
            self.announce_as("request_denied", user.row_id(), None, &label(&r), &text);
        } else if last {
            let text = format!("approved by {}{because}", user.username);
            self.announce_as("request_approved", user.row_id(), None, &label(&r), &text);
        } else {
            self.db.exec(
                "UPDATE requests SET step = step + 1 WHERE id = ? AND step = ?",
                params![id, r.step],
            )?;
            let text = format!(
                "approved by {} (step {} of {}){because}",
                user.username,
                r.step + 1,
                self.steps()
            );
            self.announce_as("request_pending", user.row_id(), None, &label(&r), &text);
        }
        self.request(id)
    }

    /// Everyone agreed: put the title in the library and the pipeline to work.
    async fn fulfil(&self, r: &RequestRow) -> Result<()> {
        let (d, episodes) = self.look_up(r.kind, r.tmdb, r.seasons.as_deref()).await?;
        let all = r.kind == Kind::Tv && r.seasons.is_none();
        let how = Adding {
            storage: r.storage,
            all_seasons: all,
            online: Online::Pending,
            only: None,
        };
        let t = self.upsert(&d, &episodes, &how)?;
        self.db
            .exec("UPDATE titles SET monitored = 1 WHERE id = ?", [t.id])?;
        if r.storage == Storage::Local {
            // Items that were there already, online only.
            let more: Vec<_> = self
                .db
                .title_items(t.id)?
                .into_iter()
                .filter(|i| {
                    r.seasons.as_ref().is_none_or(|s| s.contains(&i.season))
                        && i.storage == Storage::Online
                })
                .collect();
            self.set_storage(&more, Storage::Local).await?;
        }
        self.db.exec(
            "UPDATE requests SET status = 'approved', decided = ? WHERE id = ? AND status = 'pending'",
            params![unix_now(), r.id],
        )?;
        self.wake.online.notify_one();
        self.wake.acquire.notify_one();
        Ok(())
    }

    /// Withdraw a request. Approved ones only leave the list.
    pub fn delete_request(&self, user: &User, id: i64) -> Result<()> {
        let Some(_claim) = Claimed::new(&self.busy.decide, id) else {
            return Err(conflict("someone is deciding on this request right now"));
        };
        let r = self.request(id)?;
        let own = r.user_id == user.id && r.status == RequestStatus::Pending;
        if !own {
            user.need(Permission::ApproveRequests)?;
        }
        self.db.exec("DELETE FROM requests WHERE id = ?", [id])?;
        Ok(())
    }

    /// What of a title `user` asked for (and was granted).
    pub fn requested_by(&self, user: &User, kind: Kind, tmdb: u64) -> Result<Asked> {
        let granted = self.db.list(
            "SELECT * FROM requests
             WHERE user_id = ? AND kind = ? AND tmdb = ? AND status = 'approved'",
            params![user.id, kind, tmdb],
            RequestRow::read,
        )?;
        if granted.iter().any(|r| r.seasons.is_none()) {
            return Ok(Asked::Everything);
        }
        Ok(Asked::Seasons(
            granted
                .into_iter()
                .filter_map(|r| r.seasons)
                .flatten()
                .collect(),
        ))
    }

    pub fn approvals(&self, id: i64) -> Result<Vec<Approval>> {
        self.db.list(
            "SELECT a.*, u.username FROM approvals a LEFT JOIN users u ON u.id = a.user_id
             WHERE a.request_id = ? ORDER BY a.id",
            [id],
            |r| {
                Ok(Approval {
                    step: r.get("step")?,
                    user: r.get("username")?,
                    approved: r.get("approved")?,
                    note: r.get("note")?,
                    at: r.get("at")?,
                })
            },
        )
    }
}

fn label(r: &RequestRow) -> String {
    let mut s = r.name.clone();
    if let Some(y) = r.year {
        s += &format!(" ({y})");
    }
    if let Some(n) = &r.seasons {
        let list: Vec<String> = n.iter().map(u32::to_string).collect();
        s += &format!(", season {}", list.join(", "));
    }
    s
}

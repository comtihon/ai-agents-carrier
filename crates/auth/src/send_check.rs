//! Request handlers need futures that can move between threads. Nothing here
//! runs: it compiles or it does not.

use carrier_core::model::{Caller, Document, GranteeType, Owned};

use crate::access::{GrantRequest, ScopeRequest, Scoped};
use crate::login::LoginScriptStore;
use crate::teams::Teams;

fn is_send<T: Send>(_: T) {}

#[allow(dead_code)]
fn scoped<T: Document + Owned>(scoped: &Scoped<T>, c: &Caller, item: T, grant: &GrantRequest) {
    let scope = &ScopeRequest::default();
    is_send(scoped.list(c));
    is_send(scoped.find(c, ""));
    is_send(scoped.get(c, ""));
    is_send(scoped.find_by_name(c, ""));
    is_send(scoped.find_for_workflow(c, "", ""));
    is_send(scoped.granted_to_workflow(c, ""));
    is_send(scoped.create(c, item.clone(), scope));
    is_send(scoped.update(c, item.clone(), scope));
    is_send(async move {
        let checked = scoped.check_change(c, item.clone(), scoped.read(c, "").await?, scope).await?;
        scoped.store_change(checked).await?;
        let checked = scoped.check_change(c, item, scoped.read(c, "").await?, scope).await?;
        scoped.store_written_back(checked).await
    });
    is_send(async move { scoped.delete_written_back(c, &scoped.check_delete(c, "").await?).await });
    // A change that borrows, as those of services do.
    is_send(scoped.edit(c, "", scope, |stored| async move { scoped.get(c, stored.id()).await }));
    is_send(scoped.delete(c, ""));
    is_send(scoped.grants(c, ""));
    is_send(scoped.grant(c, "", grant));
    is_send(scoped.revoke(c, "", ""));
    is_send(scoped.find_grant(c, "", GranteeType::User, ""));
    is_send(scoped.grant_candidates(c, ""));
}

#[allow(dead_code)]
fn teams(teams: &Teams, c: &Caller) {
    is_send(teams.list(c));
    is_send(teams.create(c, ""));
    is_send(teams.rename(c, "", ""));
    is_send(teams.delete(c, ""));
    is_send(teams.set_member(c, "", "", None));
    is_send(teams.remove_member(c, "", ""));
    is_send(teams.users(c));
    is_send(teams.set_user_team(c, "", None, None));
    is_send(teams.delete_user(c, ""));
}

#[allow(dead_code)]
fn login_script(store: &LoginScriptStore) {
    is_send(store.get());
    is_send(store.save(None, None));
}

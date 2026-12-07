//! The live plugin (plugins/live): only its notification visibility rule
//! (ee3689b8566) is ported, so the Feed hides a live_invitation the user
//! can no longer see. Its rooms, calls and pages are not.

use crate::guardian::{Guardian, auto_groups};
use crate::notifications::feed::{data_id, exists};
use crate::site_settings::{SettingError, SiteSettings};

/// `live_invitation`
pub const RULE_TYPES: &[i32] = &[1000];

/// `enabled_site_setting :live_enabled`
pub fn enabled(settings: &SiteSettings) -> Result<bool, SettingError> {
    Ok(settings.get("live_enabled")?.truthy())
}

/// The rule for live_invitation: the room the data names is one of
/// `Live::Room.visible_to(guardian)`, ephemeral rooms included.
pub fn rule(settings: &SiteSettings, guardian: &Guardian) -> Result<String, SettingError> {
    let room = format!("live_rooms.id = {}", data_id("room_id"));
    if !enabled(settings)? {
        return Ok("FALSE".to_string());
    }
    let allowed = settings.group_ids("live_allowed_groups")?;
    // can_access_live?
    if !(guardian.is_authenticated() && guardian.in_any_groups(settings, &allowed)?) {
        // live_public_access?
        let public = !settings.get("login_required")?.truthy()
            && allowed.contains(&auto_groups::ANONYMOUS_USERS);
        return Ok(if public {
            exists(&format!(
                "SELECT 1 FROM live_rooms WHERE live_rooms.public = TRUE AND ({room})"
            ))
        } else {
            "FALSE".to_string()
        });
    }
    if guardian.is_staff() {
        return Ok(exists(&format!("SELECT 1 FROM live_rooms WHERE ({room})")));
    }
    let user_id = guardian.user_id().unwrap_or(0);
    Ok(exists(&format!(
        "SELECT 1 FROM live_rooms WHERE (live_rooms.public OR live_rooms.creator_id = {user_id} \
           OR EXISTS (SELECT 1 FROM live_room_memberships \
             WHERE live_room_memberships.room_id = live_rooms.id \
               AND live_room_memberships.user_id = {user_id})) \
         AND ({room})"
    )))
}

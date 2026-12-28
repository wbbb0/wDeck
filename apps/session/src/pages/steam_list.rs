//! The Steam list has one host and one session-owned service projection.
use super::*;

impl Core {
    pub(crate) fn exchange_focus_to(&mut self, owner: Option<Role>) -> Result<()> {
        if self.pages.view(STEAM_LIST) != Some(View::SteamList) {
            return Ok(());
        }
        if owner == Some(STEAM_LIST) {
            if self.steam_list.resume_presence() || !self.pages.permits.contains_key(&STEAM_LIST) {
                self.render_page(STEAM_LIST)?;
            }
        } else {
            self.steam_list.covered();
            if let Some(permit) = self.pages.permits.remove(&STEAM_LIST) {
                self.emit_page(
                    STEAM_LIST,
                    Event::SuspendPage {
                        revision: permit.wire.revision,
                    },
                );
            }
        }
        Ok(())
    }

    // Background reports update the domain model only. On return the host
    // receives one fresh projection, including any completed file operation.
    pub(crate) fn refresh_steam_list_page(&mut self) -> Result<()> {
        if self.pages.view(STEAM_LIST) == Some(View::SteamList)
            && self.pages.permits.contains_key(&STEAM_LIST)
        {
            self.render_page(STEAM_LIST)?;
        }
        Ok(())
    }
}

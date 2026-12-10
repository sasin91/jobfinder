//! Built-in mail drivers registered with `MailManager::with_defaults()`.

pub mod mailto;
pub mod tidemail;

use super::MailManager;

pub fn register_defaults(manager: &mut MailManager) {
    tidemail::register(manager);
    mailto::register(manager);
}

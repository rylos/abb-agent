//! Running in a container. The image says so with `ABB_AGENT_CONTAINER=1`: nothing is guessed,
//! and without the variable the agent does nothing differently.

use std::ffi::OsStr;
use std::sync::OnceLock;

const VAR: &str = "ABB_AGENT_CONTAINER";

/// The agent runs in a container.
pub fn inside() -> bool {
    static INSIDE: OnceLock<bool> = OnceLock::new();
    *INSIDE.get_or_init(|| is_set(std::env::var_os(VAR).as_deref()))
}

fn is_set(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Why no backup can be made with this configuration, if none can: `exclude_subvolumes` is set in
/// a container. The subvolumes left out do not exist in a restored system; on a host
/// abb-agent-fixup.service recreates them early at boot, in a container nothing does.
pub fn refusal() -> Option<String> {
    refuses(inside(), &crate::config::get().btrfs.exclude_subvolumes)
}

fn refuses(inside: bool, exclude: &[String]) -> Option<String> {
    (inside && !exclude.is_empty()).then(|| {
        format!(
            "exclude_subvolumes is set, which does not work in a container: nothing would recreate those subvolumes \
             after a restore, and the restored system may not boot. Remove it from {} and restart the container (they \
             are then backed up), or run the agent on the host",
            crate::config::path()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_variable_says_it_is_a_container() {
        let set = |v: &str| is_set(Some(OsStr::new(v)));
        assert!(set("1") && set("true"));
        assert!(!set("") && !set("0") && !is_set(None));
    }

    #[test]
    fn excluded_subvolumes_are_refused_only_in_a_container() {
        let games = ["@games".to_string()];
        let why = refuses(true, &games).unwrap();
        assert!(why.contains("exclude_subvolumes") && why.contains("Remove it") && why.contains("on the host"), "{why}");
        assert_eq!(refuses(true, &[]), None);
        assert_eq!(refuses(false, &games), None);
        assert_eq!(refuses(false, &[]), None);
    }
}

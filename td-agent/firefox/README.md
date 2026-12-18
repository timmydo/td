# Check Firefox tab discovery

This developer setup requires a Linux Firefox and td-agent running
under the same account with the same state directory. Packaged td
Firefox runs in a separate jail. Leave its grants unchanged.

The add-on uses [native messaging](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_messaging)
and the [tabs API](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/tabs/query).
Use a test profile. Any process with your account's access to td-agent
state can request a list while the add-on is connected. A Super+A
tool call shares the result with your model provider. Even without
query strings or fragments, titles and URL paths can reveal private
information. The add-on cannot click or read page content.

1. From the repository root build with
   `cargo build --frozen --manifest-path td-agent/Cargo.toml`.
2. Copy `org.tdlinux.tabs.json` into
   `~/.mozilla/native-messaging-hosts/` and set its `path` to the
   absolute path of the built executable, normally
   `td-agent/target/debug/td-agent` under this checkout. Follow
   [Mozilla's manifest instructions](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_manifests).
3. In `about:debugging` choose **This Firefox** and
   [Load Temporary Add-on](https://extensionworkshop.com/documentation/develop/temporary-installation-in-firefox/).
   Select this directory's `manifest.json`. Use only one profile.
4. Open the same web page in two normal windows and a private window.
   Run `td-agent/target/debug/td-agent firefox-tabs`. Check for two
   distinct window and tab IDs with matching titles. Only the two
   normal tabs should appear. Check that URL queries and fragments
   are absent. With more than six eligible tabs, use the printed
   next offset, for example `td-agent/target/debug/td-agent firefox-tabs 6`.
   Each page is a fresh query. If tabs move, start again at zero.
5. Remove the temporary add-on and repeat the command. It should
   report that Firefox tabs are unavailable. Remove the native
   manifest you installed. To reconnect after a host failure, correct
   the manifest if necessary and reload the add-on.

Open `test.html` directly in a regular browser tab for the standalone
filter test. It substitutes fixture tabs and a fake native port. It
should display **Passed** without requiring the add-on.

The extension skips hidden tabs, non-web pages, URLs with user
information and addresses longer than 512 characters after removing
the query and fragment. Titles are limited to 96 characters. A
window's active tab need not be in the foreground on the desktop.
Titles containing `://`, `?` or `#` are blanked so a shortened address
cannot reintroduce a query or fragment, even after the URL changes.

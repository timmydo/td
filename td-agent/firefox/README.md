# Check Firefox tab discovery

The add-on uses [native messaging](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_messaging)
and the [tabs API](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/tabs/query).
Use a test profile. Any process with your account's access to td-agent
state can request a list while the add-on is connected. A Super+A
tool call shares the result with your model provider. Even without
query strings or fragments, titles and URL paths can reveal private
information. The add-on cannot click or read page content.

## Confined Firefox on td

Use a deployment with the `firefox-tabs` session service and a
Firefox build that includes Mozilla's
[Linux native messaging proxy](https://github.com/mozilla-firefox/firefox/blob/main/toolkit/components/extensions/NativeMessagingProxy.cpp).
The service starts the host in the primary account on demand.
Leave the jail grants unchanged. Do not install a native host or
mount the agent's state inside Firefox.

1. Copy only `manifest.json` and `tabs.js` into a fresh directory
   under Downloads, or another directory already shared with Firefox.
2. In the test profile's `about:config`, record the current value of
   [`widget.use-xdg-desktop-portal.native-messaging-proxy`](https://github.com/mozilla-firefox/firefox/blob/main/modules/libpref/init/StaticPrefList.yaml#L20433-L20441)
   and set this integer to `1`. If the preference is missing, check
   the Firefox build for support. Creating a preference cannot install
   the component. This [routes native messaging for the profile](https://github.com/mozilla-firefox/firefox/blob/main/toolkit/components/extensions/NativeMessaging.sys.mjs#L69-L88)
   through the proxy, which serves only `org.tdlinux.tabs` for
   `tabs@tdlinux.org`. Other native hosts will be unavailable.
3. In `about:debugging` choose **This Firefox**, then **Load Temporary
   Add-on** and select the copied `manifest.json`. Use one profile.
4. Open a known web page in two normal windows and a private window.
   Run `td-agent firefox-tabs` as the primary user on the td computer.
   Verify two different window and tab IDs and no private result.
   In Super+A ask for the Firefox tabs by ID, title and address.
   Verify activity shows `firefox_tabs` without a screen capture.
5. Remove the temporary add-on and restore the previous preference.
   The CLI should report that it cannot read tabs. Reload the add-on
   after a host or proxy restart. After a session bus restart, quit
   Firefox completely and relaunch it to mount the new socket. Load
   the temporary add-on again.

## Same-account developer setup

Use Linux Firefox and td-agent with the same account and state directory.

1. From the repository root build with
   `cargo build --frozen --manifest-path td-agent/Cargo.toml`.
2. Copy [the host manifest](../../td-busd/src/org.tdlinux.tabs.json) into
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

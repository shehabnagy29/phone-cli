# App Map JSON schema (`app-map.json` v1)

This document defines the canonical `app-map.json` v1 contract shared by `phone-cli`, `@lusor/local`, and `browseapps.sh`.

## File layout

Community app maps live under `app_maps/<slug>/app-map.json` in `github.com/lusor-ai/phone-cli`. Use lowercase kebab-case directory slugs such as `android-settings` or `ios-settings`.

## Top-level object

| Field | Type | Required | Description |
| --- | --- | --- | --- |
| `schemaVersion` | integer | Yes (omitted defaults to `1` on read) | Schema version. Must be `1`. |
| `app` | string | No | Primary Android package name or iOS bundle identifier for the mapped app. |
| `platform` | `"android" \| "ios"` | Yes | Mobile platform the map was recorded on. |
| `sanitized` | boolean | Yes for strict maps (defaults to `false` on read) | Set to `true` by `phone map sanitize`. Strict validation requires `true`. |
| `session_id` | string | No (forbidden in shared maps) | Recording session ID accepted on read from `@lusor/local` payloads and stripped by `phone map sanitize`. |
| `screens` | `AppMapScreen[]` | Yes (non-empty) | Unique screen nodes visited in the app. |
| `edges` | `AppMapEdge[]` | Yes | Directed transitions observed between screens. |

## `AppMapScreen` object

| Field | Type | Required | Description |
| --- | --- | --- | --- |
| `key` | string | Yes | Unique deterministic screen key (`"k"` + first 32 lowercase hex chars of `SHA-256(JSON.stringify([app, title, layout]))`). |
| `app` | string | Yes | Android package name or iOS bundle identifier active on this screen. |
| `title` | string | Yes | Normalized human-readable screen heading or title (up to 80 characters, or `""` when untitled). |
| `layout` | string | Yes | Structural layout signature for the screen. Canonical writers emit `chrome:v1` (see below); legacy v1 layout strings remain readable under `schemaVersion: 1`. |
| `controls` | `string[]` | Yes | Deduplicated interactive control labels visible on this screen (up to 40 labels, each up to 80 characters). |

### Deterministic `key` formula

Screen keys are byte-for-byte identical between Rust (`phone-cli`) and TypeScript (`@lusor/local`):

```text
key = "k" + hex(sha256(utf8(JSON.stringify([app, title, layout])))).slice(0, 32)
```

`phone map sanitize` recomputes every screen key after redacting text fields, merges any screens that collapse to the same key, and remaps all edge `from` and `to` references cleanly.

## Screen fingerprinting (`chrome:v1`)

Canonical screen fingerprinting (`stableChromeFingerprint` in `@lusor/local`, mirrored in `phone-cli`) derives `title`, `layout`, and `key` from stable UI chrome rather than volatile list rows or whole-screen widget counts. It keeps `schemaVersion: 1` and the `key` formula above unchanged.

### Input geometry and height fallback

Each input element provides `cls`, optional `id`, `text`, and `desc`, a `frame` tuple `[x, y, w, h]`, and optional booleans `interactive`, `scrollable`, and `password`.

- Screen height uses `size.height` when finite and `> 0`. When `size` is omitted or invalid, height falls back to the maximum `y + h` across elements with finite coordinates and `w > 0`, `h > 0`.
- If the resolved height is not finite or `<= 0` (for example, an empty element list with no `size`), the fingerprint is `title: ""`, `layout: "chrome:v1|empty"`, and `key` computed from `[app, "", "chrome:v1|empty"]`.
- Elements with non-finite coordinates, `w <= 0`, or `h <= 0` are ignored.
- An element's label is its whitespace-collapsed `text` when non-empty, otherwise its whitespace-collapsed `desc`.
- Geometric containment checks whether an inner element has strictly smaller area and its center `(cx, cy)` falls within the outer element's bounds expanded by `2px` on each side.

### Exclusions

Elements matching any of these rules are excluded before extracting `title` and `layout`:

- **Status bar and system chrome:** bottom edge `y2 <= 0.04 * height`, or raw resource-ID tail in `statusbarbackground`, `navigationbarbackground`, `status_bar`, or `nav_bar_background`.
- **Soft keyboard:** class matching `^(?:XCUIElementType)?Key$` (case-insensitive) or raw resource-ID tail matching `^key_|keyboard|ime_`.
- **Transient overlays:** class matching `ProgressBar`, `ProgressIndicator`, or `ActivityIndicator`, or raw resource-ID tail matching `insertion_handle`, `snackbar`, `toast`, `progress`, `tooltip`, `badge`, `unread`, `notification_dot`, or `^popoverdismissregion$`.
- **Scrollable feeds:** containers where `scrollable === true` or class matches `RecyclerView`, `ListView`, `GridView`, `ScrollView`, `NestedScrollView`, `ViewPager`, `WebView`, `Table`, or `CollectionView`, with `h >= 0.15 * height` and not matching a bottom navigation or tab bar. Elements geometrically inside a scroll container are excluded from `title`, `h`, non-bottom-bar `f`, and `a`.

### Title extraction and untitled screens

Title candidates exclude elements inside scroll containers or bottom navigation bars (and bottom bar containers themselves). Every candidate label passes `sanitizeScreenTitle`:

- Collapse whitespace runs to one space and trim. Drop empty strings and strings longer than `80` characters.
- Drop status values: clocks (`9:41`, `9:41 AM`), battery percentages (`100%`), and network indicators (`5G`, `4G`, `LTE`, `Wi-Fi`, `No Service`, `SOS`).
- Require at least one Unicode letter (`\p{L}`).
- Drop strings matching PII or secret patterns (see below).
- Drop generic chrome icon labels (`navigate up`, `back`, `close`, `dismiss`, `more options`, `search`, `menu`, `share`, `more`).
- Clip strings longer than `79` characters to `79` characters plus a Unicode ellipsis (`U+2026`).

Candidates are ranked in two tiers, sorted top-left first (`y` ascending, then `x` ascending) within each tier. Tier 1 always beats Tier 2:

1. **Tier 1 (`y <= 0.35 * height`):** elements whose class matches `Toolbar`, `NavigationBar`, or `Heading` (excluding `NavigationBarView` and `BottomNavigation`), whose clean resource-ID tail matches `title`, `toolbar_title`, `header_title`, `action_bar_title`, `page_title`, `screen_title`, or `heading`, or static text elements geometrically inside a non-scroll header bar (`Toolbar` or `NavigationBar` with `y <= 0.35 * height`).
2. **Tier 2 (`y <= 0.22 * height` and `y2 > 0.04 * height`):** non-interactive, non-password static text elements (`TextView`, `AppCompatTextView`, `MaterialTextView`, `StaticText`, `Heading`, `text`) that are not tab, button, or input classes.

When neither tier yields a valid candidate, `title` remains `""`. Leaving untitled screens empty keeps `phone map route` and `resolveMapRoute` safe, because route resolution joins untitled screens by `key` instead of collapsing distinct untitled screens together.

### `layout` band grammar and token caps

A `chrome:v1` layout string starts with `chrome:v1` followed by one or more non-empty bands in fixed order (`h`, `f`, `a`), separated by `|`:

```text
chrome:v1|h=<tokens>|f=<tokens>|a=<tokens>
chrome:v1|empty
```

- Empty bands are omitted. When all three bands are empty, `layout` is `chrome:v1|empty`.
- Tokens inside each band are deduplicated, sorted in ascending UTF-16 code-unit order, and joined with `,`.
- **Per-band caps:** `h` keeps at most `6` tokens; `f` keeps at most `8` tokens; `a` keeps at most `8` tokens.
- **Token length cap:** `32` characters per token. In the `a` band, `btn:` counts toward the `32`-character limit, leaving at most `28` characters for the button slug.
- **Total layout cap:** `240` characters. Bands are appended in order (`h`, `f`, `a`), stopping before a token would exceed `240` characters; a band with zero fitting tokens is omitted.

Band contents:

- **`h` (header band):** elements with `cy <= 0.16 * height`, outside scroll containers, not a header bar container, and either `interactive === true` or a header control class (`EditText`, `TextField`, `SearchField`, `SearchView`, `SearchAutoComplete`, `AutoCompleteTextView`, `SecureTextField`, `Button`, `ImageButton`, `MaterialButton`, `AppCompatButton`, `Tab`, `TabView`, `SegmentedControl`, `BackButton`, `button`, `icon`, `back`, `input`). Mapped to canonical roles (`search`, `input`, `tab`, `back`, `close`, `menu`, `share`, `more`, `settings`, `filter`, `add`) or a sanitized non-generic clean resource-ID tail.
- **`f` (footer and bottom navigation band):** non-container elements either geometrically inside a detected bottom navigation or tab bar (`TabBar`, `TabLayout`, `BottomNavigation`, `NavigationBarView`, or raw ID tail matching `bottom_nav`, `tab_bar`, `tab_layout`, `nav_bar`, `navigation_bar`, with `h <= 0.20 * height` and `cy >= 0.78 * height`) that are interactive or tab/button/text classes, or outside scroll containers with `cy >= 0.82 * height` and interactive or tab/button classes. Trailing numeric badge counts (such as `Library 3`, `Alerts (12)`, or `[9+]`) are stripped from labels before tokenization. Unlabeled controls fall back to a sanitized non-generic clean resource-ID tail when they do not wrap a smaller labeled child.
- **`a` (fixed non-scroll action controls band):** elements with `0.16 * height < cy < 0.82 * height`, outside scroll containers and bottom bars, and not header or bottom bar containers. Semantic controls emit bare role tokens: `password` (`password === true` or `SecureTextField`), `search`, `input`, `switch`, `checkbox`, `radio`, `slider`, and `picker`. Other interactive controls and buttons (excluding scroll containers) emit `btn:<slug>` from a sanitized label when the label has `<= 24` characters and `<= 3` words, or `btn:<rid>` from a sanitized non-generic clean resource-ID tail when unlabeled and not wrapping a smaller labeled child.

### Resource-ID filtering, token normalization, and PII scrubbing

- **Resource-ID tail filtering (`ridTail`):** strips any `:id/` prefix and leading `/` path segments, lowercases, and rejects tails that are empty, longer than `32` characters, all digits, contain a UUID, contain a 16+ character alphanumeric segment with at least one digit, or contain 10+ consecutive digits. Generic structural IDs (`container`, `root`, `content`, `wrapper`, `layout`, `toolbar`, `title`, `bottom_nav`, and similar chrome wrappers) are skipped as fallback tokens.
- **Token normalization:** applies NFKC normalization and lowercasing, replaces characters outside `[a-z0-9\s_-]` (including grammar delimiters `|`, `,`, and `=`) with spaces, collapses runs of whitespace, hyphens, and underscores to `_`, trims leading and trailing `_`, rejects empty or all-digit results, and clips to the token length cap without leaving a trailing `_`.
- **PII and secret scrubbing:** any `title`, `f` label, or `a` label containing `@` or an email address, a run of 7+ digits (allowing spaces, dots, hyphens, or parentheses), a URL (`http://`, `https://`, `www.`), a JWT (`eyJ...`), a `Bearer` token, a common API key prefix (`sk_live_`, `pk_live_`, `rk_live_`, `sk_test_`, `pk_test_`, `rk_test_`, `sk-`, `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `xox..._`, `AKIA...`, `AIza...`), or a 20+ character mixed-alphanumeric opaque token is dropped before entering `title` or `layout`.

### Cross-language golden test vectors

Shared golden test vectors live at `app_maps/fingerprint-vectors.json` in `github.com/lusor-ai/phone-cli`, mirrored at `packages/local/tests/fixtures/fingerprint-vectors.json` in `github.com/lusor-ai/lusor`.

The file has top-level fields `schemaVersion` (`1`), `algorithm` (`"chrome:v1"`), `vectors`, `invarianceGroups`, and `distinctGroups`:

- Each entry in `vectors` specifies `name`, `description`, `input` (`app`, `size`, `elements`), and `expected` (`title`, `layout`, `screenId`).
- `expected.screenId` is the `AppMapScreen.key` computed from `[input.app, expected.title, expected.layout]`.
- Every implementation (`@lusor/local`, `phone-cli`, and downstream consumers) must produce byte-for-byte identical `title`, `layout`, and `key === expected.screenId` for every vector.
- Vectors listed in the same `invarianceGroups` entry (keyboard and typed text changes; feed row, unread badge, progress indicator, and snackbar changes) must produce identical `screenId` values.
- Vectors listed in the same `distinctGroups` entry (distinct screens in the same app, including distinct untitled screens) must produce pairwise-distinct `screenId` values.

## `AppMapEdge` object

| Field | Type | Required | Description |
| --- | --- | --- | --- |
| `from` | string | Yes | Source screen `key`. Must exist in `screens`. |
| `app` | string | Yes | App identifier in which the action executed. |
| `action` | `AppMapAction` | Yes | Action taken to transition from `from` to `to`. |
| `to` | string | Yes | Destination screen `key`. Must exist in `screens`. |
| `count` | integer | Yes (defaults to `1` on read) | Observed traversal count for this edge. |

### `AppMapAction` object

| Field | Type | Required | Description |
| --- | --- | --- | --- |
| `verb` | string | Yes | Action verb such as `"tap"`, `"step"`, `"type"`, `"swipe"`, `"key"`, `"back"`, or `"open_app"`. |
| `kind` | `"label" \| "text" \| "desc" \| "res" \| "describe" \| "point"` | Yes | Selector kind used for the action. Strict maps forbid `"point"`. |
| `value` | string | Yes | Semantic label, resource ID, or value (empty string only on unsanitized `"point"` edges). |

## Route resolution semantics (`phone map route`)

`phone map route` implements the same shortest-path BFS rules as `resolveMapRoute` in `@lusor/local`:

1. Normalize labels and screen titles with NFKC-compatible folding, collapse runs of whitespace, hyphens, and underscores to a single space, trim, and lowercase.
2. Include only screens matching the target `app`, joining screens by normalized `(app, title)` when titled or by `key` when untitled.
3. Include only edges where `action.verb` is `"tap"` or `"step"` and `action.kind` is `"label"`, `"text"`, or `"desc"`.
4. Ignore self-loops (`from == to`) and back controls (`"navigate up"`, `"back"`, and the app identifier or its trailing segment).
5. Order outgoing edges deterministically by `count` descending, then `label` ascending.
6. Run shortest-path BFS up to `maxDepth <= 8` starting from `--from-title` when a route exists from that screen, or from root screens with no incoming route edges.

## Sanitization and strict validation

`phone map sanitize` performs the following scrub before marking `sanitized: true`:

- Strips `session_id`.
- Redacts emails (`[redacted-email]`), phone numbers (`[redacted-phone]`), JWTs, bearer tokens, and API keys (`[redacted-secret]`), and 13-19 digit card-like runs (`[redacted-number]`).
- Drops raw coordinate-only `point` edges by default so only semantic routes remain.
- Recomputes every screen `key` and remaps all edge `from` and `to` references.

`phone map validate <path> --strict` fails with a non-zero exit code when any of these checks fail:

- Invalid JSON or `schemaVersion != 1`.
- `platform` is not `"android"` or `"ios"`.
- `screens` is empty, or any screen `key` is empty or duplicated.
- Any edge `from` or `to` does not match a screen `key`, or has an unknown `action.kind`.
- `session_id` is present, or any screen or edge field matches email, phone, card-like number, JWT, bearer token, or API key patterns.
- `sanitized` is not `true` (`--strict`).
- Any edge uses `action.kind == "point"` (`--strict`).

## Example

```json
{
  "schemaVersion": 1,
  "app": "com.android.settings",
  "platform": "android",
  "sanitized": true,
  "screens": [
    {
      "key": "kb7a3f6e4d0c29effac400325ce15ccff",
      "app": "com.android.settings",
      "title": "Network & internet",
      "layout": "chrome:v1|h=back,help_action|a=btn:add_network,checkbox,radio,slider",
      "controls": ["Auto-connect", "Automatic"]
    }
  ],
  "edges": []
}
```

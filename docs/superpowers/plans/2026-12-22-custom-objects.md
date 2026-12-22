# Custom Objects Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let users add artists, albums, singles and songs by hand, before MusicBrainz lists them (issue #50).

**Architecture:** Custom rows live in the existing tables with `custom = true` and a random UUID as `mbid`, so existing queries keep working. New handlers go in `src/custom.rs`. `library::refresh` keeps custom albums and turns one into the official album when the source lists it.

**Tech Stack:** Rust, Axum, Askama, SQLx/Postgres, htmx, Bulma. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-22-custom-objects-design.md`

## Global Constraints

- Work on a new branch `feat/custom-objects` from `main`, not on `fix/update-check-registry`.
- Prefix every git command with `GIT_SSH_COMMAND="ssh -F ~/.ssh/config"`. Conventional Commits, ending with `Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>`.
- Every handler takes `auth::User`. SQL uses runtime `sqlx::query*` with `.bind()`.
- Templates follow the `bulma-ui` skill: Bulma classes only, no CDN, no custom CSS.
- Add forms are htmx modals. `library::image_error` answers 200 with an HTML notification, so each form has an empty `aria-live="polite"` div in its modal body as `hx-target`. Success answers with an `HX-Redirect` header.
- Removing a custom item never deletes files from disk.
- Custom items cause no metadata or image requests.
- Not included: editing custom items, MCP tools, linking a custom artist to its official entry.

## Review Focus

1. Self-titled albums (a second "Weezer" from another year): adding one must work. Task 2 rejects only the same title, type **and year**.
2. Titles or names with no letters or digits ("???"): they normalize to an empty string and must not match each other. Tasks 1 and 2 require a non-empty normalized value.
3. Adding a song before the official tracklist is stored: the tracklist must load first, or it would never be fetched. Task 3.
4. The official album's cover was already cached from a search: the uploaded cover must win without a key conflict. Task 4.
5. Removing an album while it downloads: the download record goes too, so the confirmation must say it won't be imported. Task 2.

The repo has no database tests. Pure functions get unit tests; SQL and pages are checked in the dev stack.

---

### Task 1: Custom artists

**Files:**
- Create: `migrations/0033_custom.sql`, `src/custom.rs`
- Modify: `src/main.rs` (module and routes), `src/library.rs`, `templates/artists.html`, `templates/artist.html`

**Interfaces:**
- Consumes: `library::image_error(&str) -> Response` (make it `pub(crate)`), `library::match_files(&PgPool)`.
- Produces: `custom::routes()`, `custom::required(&str) -> Option<&str>`, the `custom` columns, `ArtistPage.custom: bool`.

- [ ] **Step 1: Add the migration**

```sql
-- Added by hand; `mbid` is then a random UUID that no metadata source knows.
ALTER TABLE artists ADD COLUMN custom BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE release_groups ADD COLUMN custom BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE tracks ADD COLUMN custom BOOLEAN NOT NULL DEFAULT false;
```

- [ ] **Step 2: Write the failing test `required_trims_and_rejects_blank`** in `src/custom.rs`

```rust
assert_eq!(required("  Sigur Rós "), Some("Sigur Rós"));
assert_eq!(required("   "), None);
```

Run `cargo test required_trims`. Expected: FAIL, `required` not found.

- [ ] **Step 3: Implement `required` and `POST /artists/custom`** (form field `name`)

  - Blank name: `image_error("Enter a name.")`.
  - An artist with the same non-empty `norm_name(name)` exists: `image_error("An artist with this name is already in your library.")`.
  - In one transaction, insert the artist (`mbid` = `Uuid::new_v4()`, `sort_name` = name, `custom` = true) and an `images` row with key `artist:<mbid>` and NULL data. `load_image` reads that row as "no image" and makes no request.
  - Then run `match_files` and answer with `HX-Redirect: /artists/<id>`.

- [ ] **Step 4: Stop lookups for custom artists** in `src/library.rs`

  - `refresh_due`: select only `NOT custom`, with parentheses around the existing `OR`.
  - `refresh_artist`: if custom, redirect to the artist page without calling `refresh`.
  - `photo_list`: if custom, render an empty list without calling `photo_candidates`.

- [ ] **Step 5: Update the pages**

  - `artists.html`: an "Add custom artist" button by the search form, opening a `data-modal` form (`hx-post="/artists/custom"`). It must also be reachable when a search finds nothing or fails.
  - `artist.html`: when `custom`, show a "Custom" tag, hide Refresh and MusicBrainz, and replace the empty text with "No albums yet."

- [ ] **Step 6: Verify**

Run `cargo test && cargo clippy`. Expected: pass, no new warnings.
In the dev stack: add an artist, check that blank and duplicate names show an error, upload a photo, press Refresh all, and confirm the artist remains with no lookup warning in Logs.

- [ ] **Step 7: Commit** `feat(artists): add custom artists`

### Task 2: Custom albums and singles

**Files:**
- Modify: `src/custom.rs`, `src/library.rs`, `templates/artist.html`, `templates/album.html`

**Interfaces:**
- Consumes: `required`, `library::TYPES`, `library::match_files`, `library::image_error`.
- Produces: `custom::release_date(&str) -> Option<String>`, `AlbumRow.custom: bool`.

- [ ] **Step 1: Write the failing test `release_date_needs_a_full_valid_date`**

```rust
assert_eq!(release_date("2026-12-24").as_deref(), Some("2026-12-24"));
assert_eq!(release_date("2026-1-2").as_deref(), Some("2026-01-02"));
assert_eq!(release_date("2026-02-30"), None);
assert_eq!(release_date(""), None);
```

Run `cargo test release_date_needs`. Expected: FAIL, `release_date` not found.

- [ ] **Step 2: Implement `release_date` and `POST /artists/{id}/albums`** (fields `title`, `kind`, `date`)

  - Parse the date with `chrono::NaiveDate` and format it back, because SQL compares dates as text.
  - Errors: `"Enter a title."`, `"Pick a type."` (not in `TYPES`), `"Enter the release date."`
  - The artist has an album with the same non-empty normalized title, type and year: `"This artist already has that album."`
  - In one transaction, insert the album (`custom`, `monitored` and `tracks_fetched` all true, random `mbid`) and a NULL `images` row with key `cover:<mbid>`. `tracks_fetched` prevents tracklist requests.
  - Then run `match_files` and answer with `HX-Redirect: /albums/<id>`.

- [ ] **Step 3: Implement `POST /albums/{id}/remove`**

Delete with `WHERE id = $1 AND custom RETURNING artist_id`, then redirect to the artist. If no row matches, redirect to the album.

- [ ] **Step 4: Keep custom albums through a refresh** in `src/library.rs`

  - `refresh`: add `AND NOT r.custom` to the `DELETE FROM release_groups` query.
  - `cover_list`: if custom, render an empty list without calling `cover_releases`.
  - Add `r.custom` to both `AlbumRow` queries (artist and album pages).

- [ ] **Step 5: Update the pages**

  - `artist.html`: "Add custom album" button and modal on every artist: title, type select, `<input type="date" required>`.
  - `album.html`: when custom, show a "Custom" tag, hide MusicBrainz, and add a Remove button with `data-confirm="Remove {{ album.title }}? Files stay on disk. A download in progress will not be imported."`

- [ ] **Step 6: Verify**

Run `cargo test && cargo clippy`. Expected: pass, no new warnings.
In the dev stack:
  - Add an album to an official artist and press Refresh. It remains and shows "0 removed" for it.
  - Adding it again fails; the same title with another year works.
  - Interactive search returns results. Import one release and confirm its files attach to the custom album.
  - Remove the album and confirm its files are still on disk.

- [ ] **Step 7: Commit** `feat(albums): add custom albums and singles`

### Task 3: Custom songs

**Files:**
- Modify: `src/custom.rs`, `src/library.rs`, `templates/album.html`

**Interfaces:**
- Consumes: `required`, `library::cached_tracklist(&PgPool, i64, &str)`.
- Produces: `custom::length_ms(&str) -> Result<Option<i32>, &'static str>`, `AlbumPage.custom_songs: Vec<(i32, i32)>` (disc, position).

- [ ] **Step 1: Write the failing test `length_is_optional_minutes_and_seconds`**

```rust
assert_eq!(length_ms(""), Ok(None));
assert_eq!(length_ms("3:05"), Ok(Some(185_000)));
for bad in ["3:75", "3", "-1:00", "x:10", "99999999:00"] {
    assert!(length_ms(bad).is_err(), "{bad}");
}
```

Run `cargo test length_is_optional`. Expected: FAIL, `length_ms` not found.

- [ ] **Step 2: Implement `length_ms` and `POST /albums/{id}/songs`** (fields `disc`, `position`, `title`, `length`)

  - Use checked arithmetic. Error text: `"Write the length as minutes:seconds, like 3:05."`
  - Disc and number must be at least 1: `"Disc and number start at 1."` Blank title: `"Enter a title."`
  - Call `cached_tracklist` first. On error: `"Could not load the album's tracklist. Try again later."`
  - Insert with `custom` = true, `recording_id` = a random UUID string and `ON CONFLICT DO NOTHING`. No row inserted: `"That disc and number is already used."`
  - Answer with `HX-Redirect: /albums/<id>`.

- [ ] **Step 3: Implement `POST /albums/{id}/songs/{disc}/{position}/remove`**

Delete from `tracks` with `AND custom`, then redirect to the album. Do not touch `files`.

- [ ] **Step 4: Update the album page**

  - Load `custom_songs` in the `album` handler. `mb::Track` and `merge_tracks` stay unchanged.
  - Add an "Add song" button and modal (disc defaults to 1) on every album.
  - Custom songs get a Remove button with `data-confirm="Remove {{ t.title }} from the tracklist? Its file stays on disk."` Label it "Remove from tracklist", distinct from the existing file delete button.

- [ ] **Step 5: Verify**

Run `cargo test && cargo clippy`. Expected: pass, no new warnings.
In the dev stack: add a song to a custom album and to an official album whose page was never opened. The official album shows its full tracklist plus the song. A used number fails, and a file with the matching number attaches to the custom song.

- [ ] **Step 6: Commit** `feat(albums): add custom songs`

### Task 4: Turn a custom album into the official one

**Files:**
- Modify: `src/library.rs`, `README.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: the `custom` columns; `images` keys `cover:<mbid>`.
- Produces: `async fn adopt_custom(tx: &mut sqlx::PgConnection, artist: i64, gid: Uuid, title: &str, kind: &str) -> Result<(), sqlx::Error>`

- [ ] **Step 1: Implement `adopt_custom`**

  - Find the oldest custom album of this artist with the same type and the same non-empty `norm_name(title)`, only if no album has `mbid = gid`. If there is none, return.
  - Set its `mbid` to `gid`, `custom` to false and `tracks_fetched` to false. Do not change `id` or `monitored`; files and downloads point to `id`.
  - Delete its `tracks`; the official tracklist loads on the next view.
  - If the old cover row is `manual`, delete any `cover:<gid>` row and rename the old key to it. Otherwise delete the old row so the official cover can load.

- [ ] **Step 2: Call it in `refresh`**, inside the transaction, just before each album's `INSERT INTO release_groups`. The existing `ON CONFLICT` then updates the title and date.

- [ ] **Step 3: Verify in the dev stack**

Run `cargo test && cargo clippy` first. Expected: pass, no new warnings.
Take an official album with files, a download and an uploaded cover. Make it look custom:

```sql
WITH old AS (SELECT id, mbid FROM release_groups WHERE id = <id>),
     new AS (UPDATE release_groups r SET mbid = gen_random_uuid(), custom = true FROM old WHERE r.id = old.id RETURNING r.mbid)
UPDATE images SET key = 'cover:' || (SELECT mbid FROM new) WHERE key = 'cover:' || (SELECT mbid FROM old);
```

Open `/covers/<official mbid>` so the official cover is cached too, then press Refresh on the artist. Expected:
  - One album, same `/albums/<id>` address, no "Custom" tag, official `mbid`.
  - Files, download, monitoring and uploaded cover kept; official tracklist shown.
  - A second refresh changes nothing.
  - A custom album titled "???" is not matched to another symbol-only title.

- [ ] **Step 4: Check the pages** in light and dark themes and at mobile width.

- [ ] **Step 5: Update the docs**: a feature line in `README.md`, and in `CLAUDE.md` the `custom` flag, `src/custom.rs` and the matching rule.

- [ ] **Step 6: Commit** `feat(albums): turn custom albums into official ones on refresh`

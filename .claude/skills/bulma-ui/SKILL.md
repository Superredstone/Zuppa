---
name: bulma-ui
description: Zuppa's UI/UX conventions for Askama templates built with Bulma 1.x, Font Awesome solid and htmx. Use whenever you create or change anything in templates/, add a page, form, table, modal, button, notification or htmx partial, or touch how the app looks or behaves in the browser, even for a "small" template tweak. Keeps every page consistent with the existing ones.
---

# Zuppa UI conventions (Bulma)

The app should feel like one product: every page built from the same few pieces. Before writing markup, open the closest existing template (e.g. `templates/settings_formats.html` + its `_list.html` partial) and copy its structure. Inventing a new pattern is the last resort.

## Hard rules
- Bulma 1.x classes only. No custom CSS beyond the small `<style>` in `templates/base.html`; if something truly needs a rule, add one short, named class there (like `.text-break`, `.table-fixed`). No inline `style=` except fixed widths (inputs, table columns).
- Assets come from `/static` (vendored). Never link a CDN.
- Icons: Font Awesome solid, always `<span class="icon"><i class="fas fa-X"></i></span>`, with a `<span>` around the label next to it inside buttons.
- Colors via Bulma modifiers and variables (`is-primary`, `has-text-grey`, `var(--bulma-border-weak)`), never hex values: dark mode is `data-theme` on `<html>` and must keep working.
- Readable in both themes: pair every background with its matching text color (`has-background-X` with `has-text-X-invert`, or use the `-light`/`-dark` pairs `is-X is-light` and `has-text-X-dark` together), never set only one side. Avoid fixed shades like `has-text-white`, `has-text-black`, `has-background-white` or `has-text-grey-light` that vanish on one theme; prefer theme-aware ones (`has-text-grey`, `var(--bulma-text-weak)`, `var(--bulma-scheme-main-bis)`). Muted text must still be legible on both `scheme-main` backgrounds.

## Page skeleton
```html
{% extends "base.html" %}
{% block title %}Page · Zuppa{% endblock %}
{% block content %}
<nav class="breadcrumb"><ul><li><a href="/library">Library</a></li><li class="is-active"><a aria-current="page">Page</a></li></ul></nav>  {# only for sub-pages outside Settings #}
<h1 class="title">Page</h1>
<p class="subtitle is-6 has-text-grey">One or two plain sentences: what this page does and anything surprising.</p>
<div id="things">{% include "page_list.html" %}</div>
{% endblock %}
```
A new page gets a sidebar entry in `base.html` (right `menu-label` group) **and** the mobile `navbar-start is-hidden-tablet` list, with the same icon in both. A settings page extends `settings_base.html` instead, has no breadcrumb, and gets a line in the right group of `settings_menu.html` (the sidebar on settings pages, a foldable menu on phones). Template struct has `user: Option<User>`.

## Components (use these, in this form)
- **Header with actions**: a page's main action (Search all, Apply, a search box) goes in a `level`: `level-left` > `level-item` holds title + subtitle, `level-right` > `level-item` the action. Toolbars and filters go below the subtitle, not in the header. A page with neither keeps the title alone.
- **Detail pages** (artist, album): `media` with the 128x128 cover, then title, subtitle and a `buttons` row of `is-small` actions inside `media-content`, so the actions never move. Visible: Monitor, the searches (one `is-primary`) and Review matches when something waits; everything else goes in the More `dropdown`, Delete last after a `dropdown-divider`. base.html opens and closes any `dropdown` with a `dropdown-trigger` button. Notifications go below the header; view controls (filter tabs, grid/list toggle) come after them.
- **Grouped panel**: `box`, with a `<p class="heading mb-3">` label.
- **Tables**: `<div class="table-container"><table class="table is-fullwidth is-hoverable">`. Long paths/ids: `text-break`; fixed column widths: `table-fixed`.
- **Secondary text**: `has-text-grey`, small meta `is-size-7 has-text-grey`.
- **Status**: `tag` with `is-success` (done/ok), `is-warning` (needs attention), `is-danger` (failed), `is-info` (in progress); plain `tag` for neutral.
- **Forms**: `field` > `label` + `control` > `input`/`select`/`checkbox`; `help` under a field for hints; `control has-icons-left` for search boxes (`fa-magnifying-glass`); `field has-addons` with `button is-static` for units.
- **Buttons**: primary action `button is-primary`; row actions `button is-small`; destructive `button is-small is-danger is-light`. Confirm with the shared modal in `base.html`: `hx-confirm="Delete {{ name }}? <consequence>"` on htmx buttons, `data-confirm="..."` on plain forms. Next to it, `data-confirm-ok="Delete tag"` names the dialog's button, which is red unless `data-confirm-safe` is there too (nothing is lost). Never the browser `confirm()`. A delete that needs options (checkboxes, file details) gets its own modal on the page, same layout: Cancel left, danger button right. Common icons: add `fa-plus`, save `fa-floppy-disk`, delete `fa-trash`, search `fa-magnifying-glass`, refresh `fa-rotate`, edit `fa-pen`, confirm `fa-check`.
- **Messages**: `notification is-danger` with `role="alert"` for errors, `is-success role="status"` for confirmations, `is-warning` before irreversible actions, `is-info is-light` for progress. Empty state: `notification is-success` with `fa-check` icon and a short sentence ("Nothing to review.").
- **Modals**: `modal` (with an `id`, `role="dialog"`, `aria-modal="true"` and `aria-labelledby` naming the `modal-card-title`'s `id`) > `modal-background` + `modal-card` (`is-wide` for big previews) with `modal-card-head` (`modal-card-title`, `delete`), `modal-card-body`, `modal-card-foot buttons is-justify-content-flex-end`. Open with `data-modal="id"`, or `openModal(modal, opener)` from a script; an htmx partial can arrive with `is-active`. Close with `data-close` or `closeModal(modal)`. base.html wires these, the background, the head's `delete` and Escape, and moves the keyboard focus in and back: never toggle `is-active` or remove the modal yourself.

## htmx
- Lists live in a `*_list.html` partial included by the page and returned by the mutation handler; target its wrapper (`hx-target="#things"`, `hx-swap="outerHTML"` or innerHTML consistently with the sibling page).
- Long actions: `hx-disabled-elt="this"` and a `fa-spinner fa-spin` indicator; polling progress uses `hx-trigger="every 2s"` on an `is-info is-light` notification that swaps itself out when done.
- Live filters: `hx-trigger="input changed delay:300ms"`. Results areas get `aria-live="polite"`.
- Settings save as you go; say so in the subtitle instead of adding a Save button.

## UX tone
- Plain words, short sentences, no jargon. Say what will happen and whether it can be undone.
- Never change library files without a preview/confirmation step.
- Accessibility: `aria-label` on icon-only buttons (plus `title`), `aria-current="page"` on active breadcrumb, `role` on notifications.

## Before finishing
Check the page in both light and dark theme and at mobile width (sidebar hides, navbar burger shows).

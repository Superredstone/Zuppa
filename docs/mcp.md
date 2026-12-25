# MCP

Zuppa has a built-in [MCP](https://modelcontextprotocol.io) server, so AI assistants can look after your music for you: "what am I missing?", "add this artist and get the latest album", "why did that download fail?".

## Connect an assistant

1. Create a token under **Settings → MCP access**. It is shown only once. You can give it an expiry date or make it read-only, and removing it cuts off access at once.
2. Point your assistant at `http://<host>:8080/mcp` (Streamable HTTP) with the header `Authorization: Bearer <token>`.

With Claude Code:

```bash
claude mcp add --transport http zuppa http://<host>:8080/mcp --header "Authorization: Bearer <token>"
```

With clients that use a JSON config (the exact format varies):

```json
{
  "mcpServers": {
    "zuppa": {
      "type": "http",
      "url": "http://<host>:8080/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

Treat a token like a password, and use HTTPS (e.g. a reverse proxy) outside your home network.

## Tools

🔍 = changes nothing, so read-only tokens can use it too. Any other token can use every tool.

**Look things up**

| Tool | What it does |
|---|---|
| 🔍 `list_artists`, `list_albums`, `list_songs` | Browse artists, their albums and tracklists |
| 🔍 `list_root_folders`, `list_quality_profiles`, `list_metadata_profiles` | The music folders and profiles an artist can have |
| 🔍 `list_files` | An album's files: path, size, quality, track and how sure the match is |
| 🔍 `wanted` | Monitored albums that are missing, incomplete or below the quality target, and why |
| 🔍 `downloads` | Recent downloads with import state and live progress; takes the Downloads page's filters, like `status:stalled size:>1gb` |
| 🔍 `calendar` | Upcoming releases of monitored albums |
| 🔍 `logs` | Zuppa's log, by level or text |

**Add and monitor music**

| Tool | What it does |
|---|---|
| 🔍 `find_official_artist`, `find_official_album` | Search the online music database |
| `add_official_artist`, `add_official_album` | Add an artist with its albums, or monitor one album (adding its artist if needed) |
| `monitor_artist`, `monitor_album` | Choose which albums are monitored, and an artist's root folder and profiles |
| `refresh_artist` | Fetch an artist's album list again; albums no longer listed go, unless they have files or downloads |

**Search and download**

| Tool | What it does |
|---|---|
| `search_album` | Search for one album now and download the best result |
| `search_wanted` | Do that for every wanted album, in the background |
| 🔍 `list_releases` | An album's search results, best first, and why Zuppa would reject some |
| `grab_release` | Download one of those results |
| `retry_download` | Give up on a download, skip that release and search for another; its files stay on disk |

**Import**

| Tool | What it does |
|---|---|
| 🔍 `preview_import` | Where each file of a finished download would go, and its tag changes |
| `import_download` | Import exactly what the preview showed; refused if anything changed since |
| 🔍 `list_external` | Torrents in qBittorrent that were added outside Zuppa |
| 🔍 `suggest_external` | Albums such a torrent looks like |
| `track_external` | Make such a torrent Zuppa's download of an album |

**Look after the library**

| Tool | What it does |
|---|---|
| `scan_library` | Read the music folder again |
| 🔍 `list_review` | Files whose album is unsure |
| `decide_review` | Accept such a file as an album's, or skip it for good |
| 🔍 `preview_rename` | What the Rename page would change |
| 🔍 `list_covers`, `list_photos` | Album covers and artist photos found online |
| `set_cover`, `set_photo` | Use one of them |

**Custom items**, for music the online database doesn't list

| Tool | What it does |
|---|---|
| `add_custom_artist`, `add_custom_album`, `add_custom_song` | Add by hand; albums and songs can also go under official artists and albums |
| `edit_custom_artist`, `edit_custom_album`, `edit_custom_song` | Change custom items |
| `remove_custom_artist`, `remove_custom_album`, `remove_custom_song` | Remove custom items; files stay on disk |
| `link_custom_artist` | Merge a custom artist into its official entry |

## Good to know

- **Downloads can start by themselves.** With automatic search on, albums an assistant monitors are searched for and downloaded like any others.
- **Your files are safe.** No tool deletes music files or replaces them. If an album already has files, an import waits until you choose Replace or Discard on the Downloads page.
- **Some things can't be undone:** linking or removing custom items, and replacing a cover or photo you uploaded. Zuppa tells assistants to ask you before linking, importing or changing an image, but can't check that they do, so keep your assistant's own confirmations on.
- **Some removals are refused:** a custom artist that still has albums, and a custom album with an unfinished download.
- **Images** can only be picked from the ones found online, and are changed in Zuppa itself. Existing image files in your music folders are only replaced if you turned that on in Settings.
- **Release ids** from `list_releases` stop working after a restart; list the releases again.

**Only on the web pages:** applying renames, replacing or discarding upgrades, removing official artists and albums, deleting files, uploading music and images, and all settings, logins and tokens.

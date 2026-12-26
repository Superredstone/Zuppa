# Using Zuppa

## Search

The box in the top bar is on every page; press `/` to jump to it. It lists the artists and albums already in your library first, then **Search artists** and **Search albums**, which look the name up on MusicBrainz so you can add it. Move with the arrow keys, open with Enter, close with Escape. Enter without picking a result searches for new artists.

## Downloads

Torrents go to the first enabled qBittorrent that accepts them, Soulseek results to the slskd that found them, and Zuppa downloads YouTube results itself. Finished downloads tagged as the album are hardlinked into the library under the rename template; the rest wait on the Downloads page for **Import anyway**.

Torrents you added to qBittorrent yourself can be imported too: **Downloads → Import from qBittorrent**, pick the torrent, then the album (its artist must already be in Zuppa).

## YouTube Music

Add a **yt-dlp (YouTube Music)** client under **Settings > Download clients**; it needs no address or login, and Zuppa's image has everything it uses. Then, on an album's page:

- **Choose a release** lists matching YouTube Music albums, as AAC (about 128 kbps).
- **More > Add from link** downloads one song or a whole album from a pasted YouTube or YouTube Music link. You see what the link is before it downloads. A song joins the album's other files; if the album already has that song, or a whole album would replace files, it waits for you on the Downloads page.

Automatic search only picks YouTube for artists whose quality profile allows AAC, which the default profile doesn't. Downloads run one at a time.

> [!NOTE]
> Changes at YouTube regularly break yt-dlp; a newer Zuppa image fixes that. YouTube also sometimes blocks servers or heavy use. Check that its terms and your local law allow downloading.

## Uploads

Music on your own device goes in through **Upload**: drop songs or whole album folders, check the album suggested for each group, and add them. If the album already has files, you choose between adding to them and replacing them, which waits for your confirmation on the Downloads page. Behind a reverse proxy, see [its settings](deployment.md#reverse-proxy).

## Themes

Pick or make a theme under **Settings > Appearance**. Your own themes are JSON files in `/data/themes` (set `THEMES_PATH` to change it); copy one there to add it, no restart needed. `light` and `dark` each need these 8 colors, as `#rrggbb` (`link` is the secondary color):

```json
{
  "name": "My theme",
  "light": { "background": "#eff1f5", "text": "#4c4f69", "primary": "#8839ef", "link": "#1e66f5", "info": "#04a5e5", "success": "#40a02b", "warning": "#df8e1d", "danger": "#d20f39" },
  "dark": { "background": "#1e1e2e", "text": "#cdd6f4", "primary": "#cba6f7", "link": "#89b4fa", "info": "#89dceb", "success": "#a6e3a1", "warning": "#f9e2af", "danger": "#f38ba8" }
}
```

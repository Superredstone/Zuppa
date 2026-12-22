//! Suggests correct tags for library files.

use crate::{downloads::leading_number, library::Tags, metadata::musicbrainz::Track, sources::torznab::words};

/// The track a file is, as an index into `tracks`, and whether that is a guess from its name.
fn pair(t: &Tags, stem: &str, tracks: &[Track]) -> Option<(usize, bool)> {
    // The only track with this number on the file's disc, or on any disc without a disc tag.
    let by_number = |among: &[usize], n: Option<i32>| {
        let mut hits = among.iter().filter(|&&i| Some(tracks[i].position) == n && t.disc.is_none_or(|d| d == tracks[i].disc));
        hits.next().copied().filter(|_| hits.next().is_none())
    };
    let all: Vec<usize> = (0..tracks.len()).collect();
    let same_id: Vec<usize> = all.iter().copied().filter(|&i| t.mb_recording_id.as_ref() == Some(&tracks[i].recording_id)).collect();
    if let Some(i) = if same_id.len() == 1 { Some(same_id[0]) } else { by_number(&same_id, t.track) } {
        return Some((i, false));
    }
    let titles: Vec<String> = tracks.iter().map(|x| words(&x.title)).collect();

    let mut equal_titles = false;
    if let Some(title) = t.title.as_deref().map(words) {
        let same: Vec<usize> = all.iter().copied().filter(|&i| !title.trim().is_empty() && titles[i] == title).collect();
        if let Some(i) = if same.len() == 1 { Some(same[0]) } else { by_number(&same, t.track) } {
            return Some((i, false));
        }
        equal_titles = same.len() > 1;
    }
    // Between equal titles, a number alone must not pick a differently titled track.
    if let Some(i) = by_number(&all, t.track).filter(|_| !equal_titles) {
        return Some((i, false));
    }

    // Without the " (2)" of a second copy.
    let bare = stem
        .rsplit_once(" (")
        .filter(|(_, n)| n.strip_suffix(')').is_some_and(|n| n.parse::<u32>().is_ok()))
        .map_or(stem, |(bare, _)| bare);
    let name = words(bare);
    let ends: Vec<usize> = all.iter().copied().filter(|&i| !titles[i].trim().is_empty() && name.ends_with(&titles[i])).collect();
    let longest = ends.iter().map(|&i| titles[i].len()).max();
    let best: Vec<usize> = ends.into_iter().filter(|&i| Some(titles[i].len()) == longest).collect();
    let found = match best[..] {
        [i] => Some(i),
        [] => by_number(&all, number_in_name(bare)),
        _ => by_number(&best, number_in_name(bare)),
    };
    found.map(|i| (i, true))
}

/// "Artist - Album - 00 - Artist - Album - 03 - Numb" → 3
fn number_in_name(stem: &str) -> Option<i32> {
    // "1-03" is disc 1, track 3.
    let without_disc = |s| match str::split_once(s, '-') {
        Some((d, n)) if matches!(d.len(), 1 | 2) && d.bytes().all(|b| b.is_ascii_digit()) && n.starts_with(|c: char| c.is_ascii_digit()) => n,
        _ => s,
    };
    stem.rsplit(" - ")
        .map(without_disc)
        .filter(|p| p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|p| p.parse().ok().filter(|&n| n > 0))
        .next()
        .or_else(|| leading_number(without_disc(stem)))
}

/// Seconds the file's length is off the track's, when over 10. None when either is unknown or 0.
fn length_off(track: &Track, duration: Option<i32>) -> Option<i32> {
    let expected = (track.length_ms.filter(|&ms| ms > 0)? + 500) / 1000;
    let off = (duration.filter(|&d| d > 0)? - expected).abs();
    (off > 10).then_some(off)
}

struct Album {
    id: i64,
    mbid: String,
    title: String,
    artist: String,
    year: String,
    custom: bool,
}

/// One line of a song's form. `new` is what the input holds: the suggestion, or `now` when there is none.
struct Field {
    label: &'static str,
    name: &'static str,
    now: String,
    new: String,
    editable: bool,
}

impl Field {
    fn changed(&self) -> bool {
        self.now != self.new
    }
}

/// Typographic quotes, dashes and ellipsis as ASCII.
fn plain(s: &str) -> String {
    s.replace(['’', '‘'], "'").replace(['“', '”'], "\"").replace(['‐', '‑', '–', '—'], "-").replace('…', "...")
}

/// All nine tags in the order Title, Artist, Album artist, Album, Track, Disc, Year, Recording ID, Release group ID.
/// `typed` = the track was typed by hand, so its recording ID isn't MusicBrainz's.
fn suggest(t: &Tags, stem: &str, album: &Album, track: Option<&Track>, typed: bool) -> Vec<Field> {
    // Without a `name` the field is only shown.
    let field = |label, name: &'static str, now: Option<String>, new: Option<String>| {
        let now = now.unwrap_or_default();
        let new = new.filter(|n| !n.is_empty()).unwrap_or_else(|| now.clone());
        Field { label, name, now, new, editable: !name.is_empty() }
    };
    let title = track.map(|x| x.title.clone()).filter(|new| t.title.as_deref().is_none_or(|now| plain(now) != plain(new)));
    let artist = (t.artist.is_none() && album.artist != "Various Artists").then(|| album.artist.clone());
    let number = track.map(|x| x.position).or_else(|| number_in_name(stem).filter(|_| t.track.is_none()));
    let recording = track.filter(|_| !album.custom && !typed).map(|x| x.recording_id.clone());
    let group = (!album.custom).then(|| album.mbid.clone());
    vec![
        field("Title", "title", t.title.clone(), title),
        field("Artist", "artist", t.artist.clone(), artist),
        field("Album artist", "album_artist", t.album_artist.clone(), Some(album.artist.clone())),
        field("Album", "album", t.album.clone(), Some(album.title.clone())),
        field("Track", "track", t.track.map(|n| n.to_string()), number.map(|n| n.to_string())),
        field("Disc", "disc", t.disc.map(|n| n.to_string()), track.map(|x| x.disc.to_string())),
        field("Year", "year", t.year.clone(), Some(album.year.clone())),
        field("Recording ID", "", t.mb_recording_id.clone(), recording),
        field("Release group ID", "", t.mb_release_group_id.clone(), group),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(disc: i32, position: i32, title: &str) -> Track {
        Track { disc, position, title: title.into(), recording_id: format!("{disc}-{position}"), length_ms: Some(231_000), format: None }
    }

    fn tags(title: &str, track: Option<i32>) -> Tags {
        Tags { title: Some(title.into()).filter(|t: &String| !t.is_empty()), track, ..Tags::default() }
    }

    #[test]
    fn pairs_by_id_title_number_then_name() {
        let tracks = [track(1, 1, "One More Time"), track(1, 2, "Aerodynamic"), track(1, 3, "Digital Love")];
        let p = |t: &Tags, stem: &str| pair(t, stem, &tracks);
        let by_id = Tags { mb_recording_id: Some("1-1".into()), ..tags("Aerodynamic", None) };
        assert_eq!(p(&by_id, "zzz"), Some((0, false)));
        assert_eq!(p(&tags("digital love!", Some(2)), "zzz"), Some((2, false)));
        assert_eq!(p(&tags("aero", Some(2)), "zzz"), Some((1, false)));
        assert_eq!(p(&Tags::default(), "x - 00 - Digital Love (2)"), Some((2, true)));
        assert_eq!(p(&Tags::default(), "Daft Punk - 02 - zzz"), Some((1, true)));
        assert_eq!(p(&Tags::default(), "zzz"), None);
        let single = [track(1, 1, "Papaoutai")];
        assert_eq!(pair(&Tags::default(), "Stromae - Papaoutai - 00 - Stromae - Papaoutai", &single), Some((0, true)));

        // One recording twice on a release: the disc and number say which, else the ID doesn't.
        let twice = [track(1, 4, "Song"), track(2, 7, "Song")].map(|x| Track { recording_id: "x".into(), ..x });
        let id = Tags { mb_recording_id: Some("x".into()), ..Tags::default() };
        assert_eq!(pair(&Tags { disc: Some(2), track: Some(7), ..id }, "zzz", &twice), Some((1, false)));
        let id = Tags { mb_recording_id: Some("x".into()), ..Tags::default() };
        assert_eq!(pair(&id, "zzz", &twice), None);
    }

    #[test]
    fn ambiguous_files_stay_unpaired() {
        let discs = [track(1, 3, "A"), track(2, 3, "B")];
        assert_eq!(pair(&tags("", Some(3)), "zzz", &discs), None);
        assert_eq!(pair(&Tags { disc: Some(2), ..tags("", Some(3)) }, "zzz", &discs), Some((1, false)));
        assert_eq!(pair(&Tags::default(), "03 zzz", &discs), None);

        let intros = [track(1, 1, "Intro"), track(1, 9, "Intro")];
        assert_eq!(pair(&tags("Intro", None), "Intro", &intros), None);
        assert_eq!(pair(&tags("Intro", Some(9)), "zzz", &intros), Some((1, false)));
        assert_eq!(pair(&Tags::default(), "09 - Intro", &intros), Some((1, true)));
        // A number that fits none of the equal titles doesn't hand the file to another title.
        let between = [track(1, 1, "Intro"), track(1, 5, "Other"), track(1, 9, "Intro")];
        assert_eq!(pair(&tags("Intro", Some(5)), "zzz", &between), None);

        let longest = [track(1, 1, "You"), track(1, 2, "Lying From You")];
        assert_eq!(pair(&Tags::default(), "04 - Lying From You", &longest), Some((1, true)));

        // A title without letters or digits names nothing.
        let dots = [track(1, 1, "..."), track(1, 2, "Song")];
        assert_eq!(pair(&tags("?", None), "zzz !", &dots), None);
    }

    #[test]
    fn reads_the_number_in_a_name() {
        assert_eq!(number_in_name("Linkin Park - Live in Texas - 00 - Linkin Park - Live in Texas - 01 - Linkin Park"), Some(1));
        assert_eq!(number_in_name("05 - 99 Problems"), Some(5));
        assert_eq!(number_in_name("03 Numb"), Some(3));
        assert_eq!(number_in_name("1-03 Numb"), Some(3));
        assert_eq!(number_in_name("Daft Punk - Discovery - 1-03 - Digital Love"), Some(3));
        assert_eq!(number_in_name("Stromae - Papaoutai - 00 - Stromae - Papaoutai"), None);
    }

    #[test]
    fn warns_when_the_length_is_off() {
        let mut t = track(1, 1, "a");
        assert_eq!(length_off(&t, Some(233)), None);
        assert_eq!(length_off(&t, Some(279)), Some(48));
        assert_eq!(length_off(&t, Some(0)), None);
        assert_eq!(length_off(&t, None), None);
        t.length_ms = Some(0);
        assert_eq!(length_off(&t, Some(279)), None);
    }

    fn album(artist: &str, year: &str, custom: bool) -> Album {
        Album { id: 1, mbid: "rg".into(), title: "Discovery".into(), artist: artist.into(), year: year.into(), custom }
    }

    fn changed(fields: &[Field]) -> Vec<&str> {
        fields.iter().filter(|f| f.changed()).map(|f| f.label).collect()
    }

    #[test]
    fn suggests_values() {
        let daft = album("Daft Punk", "2013", false);
        let one = track(1, 1, "One More Time");
        let fields = suggest(&Tags::default(), "zzz", &daft, Some(&one), false);
        let all = ["Title", "Artist", "Album artist", "Album", "Track", "Disc", "Year", "Recording ID", "Release group ID"];
        assert_eq!(changed(&fields), all);
        let new: Vec<_> = fields.iter().map(|f| f.new.as_str()).collect();
        assert_eq!(new, ["One More Time", "Daft Punk", "Daft Punk", "Discovery", "1", "1", "2013", "1-1", "rg"]);
        let names: Vec<_> = fields.iter().map(|f| (f.name, f.editable)).collect();
        let edit = ["title", "artist", "album_artist", "album", "track", "disc", "year"].map(|n| (n, true));
        assert_eq!(names, [&edit[..], &[("", false), ("", false)]].concat());

        let feat = Tags { artist: Some("Stromae feat. X".into()), ..Tags::default() };
        assert!(!changed(&suggest(&feat, "zzz", &daft, Some(&one), false)).contains(&"Artist"));
        let various = album("Various Artists", "2013", false);
        assert!(!changed(&suggest(&Tags::default(), "zzz", &various, Some(&one), false)).contains(&"Artist"));

        let stop = track(1, 1, "Don’t Stop");
        assert!(!changed(&suggest(&tags("Don't Stop", None), "zzz", &daft, Some(&stop), false)).contains(&"Title"));
        let love = track(1, 3, "Digital Love");
        assert!(changed(&suggest(&tags("digital love", None), "zzz", &daft, Some(&love), false)).contains(&"Title"));

        let fields = suggest(&Tags::default(), "a - 07 - b", &daft, None, false);
        assert_eq!(changed(&fields), ["Artist", "Album artist", "Album", "Track", "Year", "Release group ID"]);
        assert_eq!(fields[4].new, "7");
        // A tag's number outranks one guessed from the name.
        assert!(!changed(&suggest(&tags("", Some(4)), "a - 07 - b", &daft, None, false)).contains(&"Track"));

        let custom = suggest(&Tags::default(), "zzz", &album("Daft Punk", "2013", true), Some(&one), false);
        assert!(!changed(&custom).iter().any(|l| l.ends_with("ID")));
        let fields = suggest(&Tags::default(), "zzz", &daft, Some(&one), true);
        let typed = changed(&fields);
        assert!(!typed.contains(&"Recording ID") && typed.contains(&"Release group ID"));
        let undated = album("Daft Punk", "", false);
        assert!(!changed(&suggest(&Tags::default(), "zzz", &undated, Some(&one), false)).contains(&"Year"));
    }
}

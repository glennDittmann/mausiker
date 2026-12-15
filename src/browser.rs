use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant, SystemTime},
};

use crossterm::{
    clipboard::CopyToClipboard,
    cursor::SetCursorStyle,
    event::{self, DisableBracketedPaste, EnableBracketedPaste, KeyCode, KeyEvent, KeyModifiers},
    execute,
};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState},
};
use ratatui_image::{
    FilterType, Resize, StatefulImage, picker::Picker, protocol::StatefulProtocol,
};

use crate::{
    artwork,
    conversion::{self, CompletedConversion},
    library::{self, Track},
    musicbrainz::{self, AlbumMatch},
};

#[derive(Debug)]
struct Album {
    group: Option<String>,
    artist: String,
    title: String,
    tracks: Vec<Track>,
}

struct FolderGroup {
    title: String,
    albums: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    AlbumMetadata,
    Folders,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackFilter {
    NoReleaseDate,
    NoGenre,
    NoArtwork,
    New,
}

impl TrackFilter {
    const OPTIONS: [Option<Self>; 5] = [
        None,
        Some(Self::NoReleaseDate),
        Some(Self::NoGenre),
        Some(Self::NoArtwork),
        Some(Self::New),
    ];

    fn label(self) -> &'static str {
        match self {
            Self::NoReleaseDate => "No release date",
            Self::NoGenre => "No genre",
            Self::NoArtwork => "No embedded cover",
            Self::New => "New (last 2 weeks)",
        }
    }
}

const HELP_CONTROLS: [(&str, &str); 19] = [
    ("j / ↓ · k / ↑", "Move selection"),
    ("Enter", "Toggle selected album, disc, or folder"),
    ("→ / l", "Expand selected album, disc, or folder"),
    ("← / h", "Collapse selected album, disc, or folder"),
    ("Space", "Play or stop the selected album's track list"),
    ("e", "Edit selected album, disc, or track metadata"),
    ("i", "Show selected file path(s)"),
    ("m", "Compare metadata and fetch MusicBrainz genres"),
    ("a", "Fetch and review missing album covers"),
    ("r", "Review and rename selected track(s)"),
    ("v", "Toggle album-metadata and folder views"),
    ("f", "Choose a track filter"),
    (
        "c",
        "Toggle selected track, disc, album, or folder in the M4A queue",
    ),
    ("C", "Review queued conversions, then start ready tracks"),
    ("d", "Review verified originals before deletion"),
    ("Ctrl-K", "Search albums and artists"),
    ("?", "Open or close this help"),
    ("Esc", "Cancel, clear search, or quit"),
    ("q", "Quit"),
];

const ACCENT: Color = Color::Cyan;
const STRUCTURE: Color = Color::LightBlue;
const EMPHASIS: Color = Color::LightYellow;
const SUCCESS: Color = Color::Green;
const WARNING: Color = Color::Yellow;
const DANGER: Color = Color::Rgb(255, 105, 180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibraryRow {
    Album(usize),
    FolderGroup(usize),
    FolderAlbum(usize),
    Disc { album: usize, disc: Option<u32> },
    Track { album: usize, track: usize },
}

enum BrowserSelection {
    Album(PathBuf),
    Disc(PathBuf),
    Group(String),
    Track(PathBuf),
}

#[derive(Clone, Copy)]
enum EditorTarget {
    Album { album: usize, edit_disc: bool },
    Disc { album: usize, disc: Option<u32> },
    Track { album: usize, track: usize },
}

struct MetadataEditor {
    target: EditorTarget,
    values: Vec<String>,
    active_field: usize,
    cursor_positions: Vec<usize>,
    validation_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedDiscMetadata {
    number: Option<u32>,
    total: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
struct MetadataValidationError {
    field: &'static str,
    message: String,
}

struct PathInspector {
    paths: Vec<PathBuf>,
    selected: usize,
    horizontal_offset: usize,
}

#[derive(Clone)]
struct LocalAlbumMetadata {
    title: String,
    artist: String,
    genre: Option<String>,
    release_date: Option<String>,
    track_count: usize,
    paths: Vec<PathBuf>,
    target: MusicBrainzTarget,
}

#[derive(Clone, Copy)]
enum MusicBrainzTarget {
    Album,
    Disc,
    Track,
}

impl MusicBrainzTarget {
    fn label(self) -> &'static str {
        match self {
            Self::Album => "album",
            Self::Disc => "disc",
            Self::Track => "track",
        }
    }
}

enum MusicBrainzComparison {
    Loading(LocalAlbumMetadata),
    Ready {
        local: LocalAlbumMetadata,
        remote: Option<AlbumMatch>,
    },
    Failed {
        local: LocalAlbumMetadata,
        error: String,
    },
}

struct Playback {
    path: PathBuf,
    title: String,
    child: Child,
    started_at: Instant,
    queue: Vec<PlaybackTrack>,
    next_track: usize,
}

#[derive(Clone)]
struct PlaybackTrack {
    path: PathBuf,
    title: String,
}

struct ConversionProgress {
    total: usize,
    processed: usize,
    successful: usize,
    unsuccessful: usize,
    current_path: Option<PathBuf>,
    started_at: Instant,
}

enum ConversionUpdate {
    Started(PathBuf),
    Finished {
        source: PathBuf,
        result: Result<CompletedConversion, String>,
    },
}

struct ConversionPreview {
    plans: Vec<ConversionPlan>,
    scroll: usize,
}

struct ConversionPlan {
    source: PathBuf,
    output: Option<PathBuf>,
    status: ConversionPlanStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConversionPlanStatus {
    Ready,
    AlreadyM4a,
    OutputExists,
    OutsideLibrary,
}

impl ConversionPreview {
    fn ready_count(&self) -> usize {
        self.plans
            .iter()
            .filter(|plan| plan.status == ConversionPlanStatus::Ready)
            .count()
    }

    fn skipped_count(&self) -> usize {
        self.plans.len() - self.ready_count()
    }
}

struct ConversionFailure {
    source: PathBuf,
    error: String,
}

struct ConversionResult {
    successful: Vec<CompletedConversion>,
    failures: Vec<ConversionFailure>,
    remaining_queued: usize,
    scroll: usize,
}

impl ConversionResult {
    fn total(&self) -> usize {
        self.successful.len() + self.failures.len()
    }
}

struct RenamePreview {
    plans: Vec<RenamePlan>,
    scroll: usize,
}

struct RenamePlan {
    source: PathBuf,
    target: Option<PathBuf>,
    status: RenameStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenameStatus {
    Ready,
    Unchanged,
    MissingTrackNumber,
    MissingDiscNumber,
    Conflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenamePathError {
    MissingTrackNumber,
    MissingDiscNumber,
}

impl RenamePreview {
    fn ready_count(&self) -> usize {
        self.plans
            .iter()
            .filter(|plan| plan.status == RenameStatus::Ready)
            .count()
    }

    fn skipped_count(&self) -> usize {
        self.plans.len() - self.ready_count()
    }
}

impl MetadataEditor {
    fn labels(&self) -> &[&str] {
        match self.target {
            EditorTarget::Album {
                edit_disc: false, ..
            } => &["Album artist", "Album", "Genre", "Release date"],
            EditorTarget::Album {
                edit_disc: true, ..
            } => &[
                "Album artist",
                "Album",
                "Genre",
                "Disc number",
                "Disc total",
                "Disc subtitle",
                "Release date",
            ],
            EditorTarget::Disc { .. } => &[
                "Album",
                "Genre",
                "Disc number",
                "Disc total",
                "Disc subtitle",
                "Release date",
            ],
            EditorTarget::Track { .. } => &[
                "Title",
                "Artist",
                "Album",
                "Genre",
                "Track number",
                "Disc number",
                "Disc total",
                "Disc subtitle",
                "Release date",
            ],
        }
    }

    fn field_index(&self, label: &str) -> Option<usize> {
        self.labels()
            .iter()
            .position(|candidate| *candidate == label)
    }

    fn value(&self, label: &str) -> Option<&str> {
        self.field_index(label)
            .and_then(|index| self.values.get(index))
            .map(String::as_str)
    }

    fn move_focus(&mut self, direction: isize) {
        let field_count = self.values.len() as isize;
        self.active_field =
            (self.active_field as isize + direction).rem_euclid(field_count) as usize;
    }

    fn insert(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let field = self.active_field;
        let cursor = self.cursor_positions[field];
        self.values[field].insert_str(cursor, text);
        self.cursor_positions[field] += text.len();
        self.validation_error = None;
    }

    fn move_cursor_left(&mut self) {
        let field = self.active_field;
        let value = &self.values[field];
        self.cursor_positions[field] = value[..self.cursor_positions[field]]
            .char_indices()
            .last()
            .map_or(0, |(index, _)| index);
    }

    fn move_cursor_right(&mut self) {
        let field = self.active_field;
        let value = &self.values[field];
        let cursor = self.cursor_positions[field];
        self.cursor_positions[field] = value[cursor..]
            .chars()
            .next()
            .map_or(cursor, |character| cursor + character.len_utf8());
    }

    fn backspace(&mut self) {
        let field = self.active_field;
        let cursor = self.cursor_positions[field];
        if cursor == 0 {
            return;
        }
        let start = self.values[field][..cursor]
            .char_indices()
            .last()
            .map(|(index, _)| index)
            .expect("a non-empty prefix has a previous character");
        self.values[field].drain(start..cursor);
        self.cursor_positions[field] = start;
    }

    fn delete(&mut self) {
        let field = self.active_field;
        let cursor = self.cursor_positions[field];
        let Some(character) = self.values[field][cursor..].chars().next() else {
            return;
        };
        self.values[field].drain(cursor..cursor + character.len_utf8());
    }

    fn cursor(&self) -> usize {
        self.cursor_positions[self.active_field]
    }

    fn release_date(&self) -> &str {
        self.value("Release date")
            .expect("every metadata editor has a release date field")
    }
}

fn metadata_editor(target: EditorTarget, values: Vec<String>) -> MetadataEditor {
    let cursor_positions = values.iter().map(String::len).collect();
    MetadataEditor {
        target,
        values,
        active_field: 0,
        cursor_positions,
        validation_error: None,
    }
}

fn single_line_paste(text: String) -> String {
    let is_separator = |c| matches!(c, '\r' | '\n' | '\t' | '\u{85}' | '\u{2028}' | '\u{2029}');
    if !text.contains(|c: char| c.is_control() || is_separator(c)) {
        return text;
    }

    let mut line = String::with_capacity(text.len());
    let mut separator = false;
    for c in text.chars() {
        if is_separator(c) {
            separator = !line.is_empty();
        } else if !c.is_control() {
            if separator && !line.ends_with(' ') && c != ' ' {
                line.push(' ');
            }
            separator = false;
            line.push(c);
        }
    }
    line
}

fn optional_number(number: Option<u32>) -> String {
    number.map_or_else(String::new, |number| number.to_string())
}

fn parse_optional_positive_number(value: &str, field: &'static str) -> Result<Option<u32>, String> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    value
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|number| *number > 0)
        .map(Some)
        .ok_or_else(|| format!("{field} must be a positive whole number or empty."))
}

fn parse_disc_editor_fields(
    editor: &MetadataEditor,
) -> Result<Option<ParsedDiscMetadata>, MetadataValidationError> {
    let Some(number_value) = editor.value("Disc number") else {
        return Ok(None);
    };
    let number =
        parse_optional_positive_number(number_value, "disc number").map_err(|message| {
            MetadataValidationError {
                field: "Disc number",
                message,
            }
        })?;
    let total = parse_optional_positive_number(
        editor
            .value("Disc total")
            .expect("disc editors include a disc total"),
        "disc total",
    )
    .map_err(|message| MetadataValidationError {
        field: "Disc total",
        message,
    })?;
    if number.is_none() && total.is_some() {
        return Err(MetadataValidationError {
            field: "Disc number",
            message: "disc number is required when disc total is set.".into(),
        });
    }
    if let (Some(number), Some(total)) = (number, total)
        && number > total
    {
        return Err(MetadataValidationError {
            field: "Disc total",
            message: "disc total cannot be smaller than disc number.".into(),
        });
    }
    Ok(Some(ParsedDiscMetadata { number, total }))
}

fn write_editor_metadata(
    path: &Path,
    editor: &MetadataEditor,
    title: Option<&str>,
    artist: Option<&str>,
    album_artist: Option<&str>,
    track_number: Option<Option<u32>>,
    disc: Option<ParsedDiscMetadata>,
) -> Result<(), String> {
    library::write_metadata(
        path,
        library::MetadataEdit {
            title,
            artist,
            album_artist,
            album: editor
                .value("Album")
                .expect("every metadata editor includes an album"),
            genre: editor
                .value("Genre")
                .expect("every metadata editor includes a genre"),
            release_date: editor.release_date(),
            track_number,
            disc: disc.map(|disc| library::DiscMetadataEdit {
                number: disc.number,
                total: disc.total,
                subtitle: editor
                    .value("Disc subtitle")
                    .expect("disc metadata includes a disc subtitle"),
            }),
        },
    )
}

struct ArtworkPreview {
    plan: artwork::Plan,
    dimensions: (u32, u32),
    image: StatefulProtocol,
}

impl ArtworkPreview {
    fn new(plan: artwork::Plan, picker: &Picker) -> Result<Self, String> {
        let image = plan.cover.preview()?;
        Ok(Self {
            plan,
            dimensions: (image.width(), image.height()),
            image: picker.new_resize_protocol(image),
        })
    }
}

enum ArtworkDialog {
    Loading,
    Ready(Box<ArtworkPreview>),
    Writing,
    Message(Vec<String>),
}

struct App {
    artwork_dialog: Option<ArtworkDialog>,
    artwork_receiver: Option<Receiver<Result<ArtworkPreview, String>>>,
    artwork_write_receiver: Option<Receiver<Vec<String>>>,
    artwork_scroll: usize,
    artwork_scroll_max: usize,
    root: PathBuf,
    albums: Vec<Album>,
    folder_albums: Vec<Album>,
    folder_groups: Vec<FolderGroup>,
    view_mode: ViewMode,
    expanded_albums: BTreeSet<usize>,
    expanded_discs: BTreeSet<(usize, Option<u32>)>,
    expanded_folder_groups: BTreeSet<usize>,
    unreadable: usize,
    state: TableState,
    search: Option<String>,
    search_input: Option<String>,
    editor: Option<MetadataEditor>,
    path_inspector: Option<PathInspector>,
    musicbrainz_comparison: Option<MusicBrainzComparison>,
    musicbrainz_receiver: Option<Receiver<Result<Option<AlbumMatch>, String>>>,
    status: Option<String>,
    playback: Option<Playback>,
    conversion_queue: Vec<PathBuf>,
    conversion_preview: Option<ConversionPreview>,
    conversion_progress: Option<ConversionProgress>,
    conversion_receiver: Option<Receiver<ConversionUpdate>>,
    conversion_successes: Vec<CompletedConversion>,
    conversion_failures: Vec<ConversionFailure>,
    conversion_result: Option<ConversionResult>,
    completed_conversions: Vec<CompletedConversion>,
    rename_preview: Option<RenamePreview>,
    delete_confirmation: Option<usize>,
    active_filter: Option<TrackFilter>,
    filter_menu: Option<usize>,
    help: Option<usize>,
    started_at: Instant,
}

pub fn run(terminal: &mut DefaultTerminal, root: PathBuf) -> io::Result<()> {
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());
    let mut app = App::scan(root);
    let result = (|| {
        execute!(
            io::stdout(),
            SetCursorStyle::BlinkingBar,
            EnableBracketedPaste
        )?;
        loop {
            app.refresh_playback();
            app.refresh_conversion();
            app.refresh_musicbrainz_comparison();
            app.refresh_artwork();
            terminal.draw(|frame| render(frame, &mut app))?;
            if !event::poll(Duration::from_millis(200))? {
                continue;
            }
            let input = event::read()?;
            if let event::Event::Paste(text) = input {
                app.handle_paste(text);
                continue;
            }
            if let event::Event::Key(key) = input {
                if !key.is_press() {
                    continue;
                }
                if app.artwork_dialog.is_some() {
                    app.handle_artwork(key.code);
                    continue;
                }
                if app.delete_confirmation.is_some() {
                    app.handle_delete_confirmation(key.code);
                    continue;
                }
                if app.rename_preview.is_some() {
                    app.handle_rename_confirmation(key.code);
                    continue;
                }
                if app.conversion_preview.is_some() {
                    app.handle_conversion_preview(key.code);
                    continue;
                }
                if app.conversion_result.is_some() {
                    app.handle_conversion_result(key.code);
                    continue;
                }
                if app.help.is_some() {
                    app.handle_help_key(key.code);
                    continue;
                }
                if app.filter_menu.is_some() {
                    app.handle_filter_menu_key(key.code);
                    continue;
                }
                if app.search_input.is_some() {
                    app.handle_search_key(key.code);
                    continue;
                }
                if app.editor.is_some() {
                    app.handle_editor_key(key);
                    continue;
                }
                if app.path_inspector.is_some() {
                    app.handle_path_inspector_key(key.code);
                    continue;
                }
                if app.musicbrainz_comparison.is_some() {
                    app.handle_musicbrainz_comparison_key(key.code);
                    continue;
                }
                if app.conversion_progress.is_some() {
                    continue;
                }
                if key.code == KeyCode::Char('k') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    app.open_search();
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') => {
                        app.stop_playback();
                        break Ok(());
                    }
                    KeyCode::Esc => {
                        if !app.clear_search() {
                            app.stop_playback();
                            break Ok(());
                        }
                    }
                    KeyCode::Char('r') => app.rename_selected(),
                    KeyCode::Char('i') => app.open_path_inspector(),
                    KeyCode::Char('m') => app.open_musicbrainz_comparison(),
                    KeyCode::Char('a') => app.open_artwork(&picker),
                    KeyCode::Char('v') => app.toggle_view(),
                    KeyCode::Char('f') => app.open_filter_menu(),
                    KeyCode::Char('c') => app.enqueue_selected(),
                    KeyCode::Char('C') => app.open_conversion_preview(),
                    KeyCode::Char('d') => app.request_delete_originals(),
                    KeyCode::Char('e') => app.open_editor(),
                    KeyCode::Char('?') => app.help = Some(0),
                    KeyCode::Down | KeyCode::Char('j') => app.next(),
                    KeyCode::Up | KeyCode::Char('k') => app.previous(),
                    KeyCode::Enter => app.toggle_selected_album(),
                    KeyCode::Char(' ') => app.toggle_playback_selected(),
                    KeyCode::Right | KeyCode::Char('l') => app.expand_selected_album(),
                    KeyCode::Left | KeyCode::Char('h') => app.collapse_selected_album(),
                    _ => {}
                }
            }
        }
    })();
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        SetCursorStyle::DefaultUserShape
    );
    result
}

impl App {
    fn scan(root: PathBuf) -> Self {
        let (tracks, unreadable) = library::scan(&root);
        Self::from_tracks(root, tracks, unreadable)
    }

    fn from_tracks(root: PathBuf, tracks: Vec<Track>, unreadable: usize) -> Self {
        let albums = group_by_album(tracks.clone());
        let folder_albums = group_by_folder(root.as_path(), tracks);
        let folder_groups = folder_groups(&folder_albums);
        let mut state = TableState::default();
        state.select((!albums.is_empty()).then_some(0));
        Self {
            root,
            albums,
            folder_albums,
            folder_groups,
            view_mode: ViewMode::AlbumMetadata,
            expanded_albums: BTreeSet::new(),
            expanded_discs: BTreeSet::new(),
            expanded_folder_groups: BTreeSet::new(),
            unreadable,
            state,
            search: None,
            search_input: None,
            editor: None,
            path_inspector: None,
            artwork_dialog: None,
            artwork_receiver: None,
            artwork_write_receiver: None,
            artwork_scroll: 0,
            artwork_scroll_max: 0,
            musicbrainz_comparison: None,
            musicbrainz_receiver: None,
            status: None,
            playback: None,
            conversion_queue: Vec::new(),
            conversion_preview: None,
            conversion_progress: None,
            conversion_receiver: None,
            conversion_successes: Vec::new(),
            conversion_failures: Vec::new(),
            conversion_result: None,
            completed_conversions: Vec::new(),
            rename_preview: None,
            delete_confirmation: None,
            active_filter: None,
            filter_menu: None,
            help: None,
            started_at: Instant::now(),
        }
    }

    fn rescan(&mut self) {
        let (tracks, unreadable) = library::scan(&self.root);
        self.albums = group_by_album(tracks.clone());
        self.folder_albums = group_by_folder(self.root.as_path(), tracks);
        self.folder_groups = folder_groups(&self.folder_albums);
        self.expanded_albums.clear();
        self.expanded_discs.clear();
        self.expanded_folder_groups.clear();
        self.unreadable = unreadable;
        self.state
            .select((!self.active_albums().is_empty()).then_some(0));
    }

    fn rescan_preserving_browser_state(&mut self) {
        let expanded_album_paths: BTreeSet<_> = self
            .expanded_albums
            .iter()
            .filter_map(|&index| {
                self.active_albums()
                    .get(index)
                    .and_then(|album| album.tracks.first())
                    .map(|track| track.path.clone())
            })
            .collect();
        let expanded_disc_paths: BTreeSet<_> = self
            .expanded_discs
            .iter()
            .filter_map(|&(album, disc)| {
                self.active_albums()
                    .get(album)
                    .and_then(|album| first_track_for_disc(album, disc))
                    .map(|track| track.path.clone())
            })
            .collect();
        let expanded_group_titles: BTreeSet<_> = self
            .expanded_folder_groups
            .iter()
            .filter_map(|&index| {
                self.folder_groups
                    .get(index)
                    .map(|group| group.title.clone())
            })
            .collect();
        let selected = match self.selected_row() {
            Some(LibraryRow::Album(index) | LibraryRow::FolderAlbum(index)) => self
                .active_albums()
                .get(index)
                .and_then(|album| album.tracks.first())
                .map(|track| BrowserSelection::Album(track.path.clone())),
            Some(LibraryRow::FolderGroup(index)) => self
                .folder_groups
                .get(index)
                .map(|group| BrowserSelection::Group(group.title.clone())),
            Some(LibraryRow::Disc { album, disc }) => self
                .active_albums()
                .get(album)
                .and_then(|album| first_track_for_disc(album, disc))
                .map(|track| BrowserSelection::Disc(track.path.clone())),
            Some(LibraryRow::Track { album, track }) => self
                .active_albums()
                .get(album)
                .and_then(|album| album.tracks.get(track))
                .map(|track| BrowserSelection::Track(track.path.clone())),
            None => None,
        };

        let (tracks, unreadable) = library::scan(&self.root);
        self.albums = group_by_album(tracks.clone());
        self.folder_albums = group_by_folder(self.root.as_path(), tracks);
        self.folder_groups = folder_groups(&self.folder_albums);
        self.unreadable = unreadable;
        self.expanded_albums = self
            .active_albums()
            .iter()
            .enumerate()
            .filter_map(|(index, album)| {
                album
                    .tracks
                    .first()
                    .is_some_and(|track| expanded_album_paths.contains(&track.path))
                    .then_some(index)
            })
            .collect();
        self.expanded_discs = self
            .active_albums()
            .iter()
            .enumerate()
            .flat_map(|(album_index, album)| {
                let expanded_disc_paths = &expanded_disc_paths;
                album_disc_keys(album).into_iter().filter_map(move |disc| {
                    first_track_for_disc(album, disc)
                        .is_some_and(|track| expanded_disc_paths.contains(&track.path))
                        .then_some((album_index, disc))
                })
            })
            .collect();
        self.expanded_folder_groups = match self.view_mode {
            ViewMode::AlbumMetadata => BTreeSet::new(),
            ViewMode::Folders => self
                .folder_groups
                .iter()
                .enumerate()
                .filter_map(|(index, group)| {
                    expanded_group_titles
                        .contains(&group.title)
                        .then_some(index)
                })
                .collect(),
        };
        let selected_row = self
            .visible_rows()
            .iter()
            .position(|row| match (row, &selected) {
                (
                    LibraryRow::Album(index) | LibraryRow::FolderAlbum(index),
                    Some(BrowserSelection::Album(path)),
                ) => self
                    .active_albums()
                    .get(*index)
                    .and_then(|album| album.tracks.first())
                    .is_some_and(|track| &track.path == path),
                (LibraryRow::FolderGroup(index), Some(BrowserSelection::Group(title))) => self
                    .folder_groups
                    .get(*index)
                    .is_some_and(|group| &group.title == title),
                (LibraryRow::Disc { album, disc }, Some(BrowserSelection::Disc(path))) => {
                    first_track_for_disc(&self.active_albums()[*album], *disc)
                        .is_some_and(|track| &track.path == path)
                }
                (LibraryRow::Track { album, track }, Some(BrowserSelection::Track(path))) => self
                    .active_albums()
                    .get(*album)
                    .and_then(|album| album.tracks.get(*track))
                    .is_some_and(|track| &track.path == path),
                _ => false,
            });
        self.state
            .select(selected_row.or_else(|| (!self.visible_rows().is_empty()).then_some(0)));
    }

    fn active_albums(&self) -> &[Album] {
        match self.view_mode {
            ViewMode::AlbumMetadata => &self.albums,
            ViewMode::Folders => &self.folder_albums,
        }
    }

    fn visible_library_totals(&self) -> (usize, usize, u64) {
        self.active_albums()
            .iter()
            .filter(|album| self.album_matches(album))
            .fold((0, 0, 0), |(albums, tracks, bytes), album| {
                let matching_tracks = album
                    .tracks
                    .iter()
                    .filter(|track| self.track_matches_filter(track));
                let track_count = matching_tracks.clone().count();
                let track_bytes = matching_tracks.map(|track| track.bytes).sum::<u64>();
                (albums + 1, tracks + track_count, bytes + track_bytes)
            })
    }

    fn toggle_view(&mut self) {
        self.view_mode = match self.view_mode {
            ViewMode::AlbumMetadata => ViewMode::Folders,
            ViewMode::Folders => ViewMode::AlbumMetadata,
        };
        self.expanded_albums.clear();
        self.expanded_discs.clear();
        self.expanded_folder_groups.clear();
        self.state
            .select((!self.active_albums().is_empty()).then_some(0));
        self.status = Some(match self.view_mode {
            ViewMode::AlbumMetadata => "Album metadata view".into(),
            ViewMode::Folders => "Folder view".into(),
        });
    }

    fn open_filter_menu(&mut self) {
        self.filter_menu = Some(
            TrackFilter::OPTIONS
                .iter()
                .position(|filter| *filter == self.active_filter)
                .unwrap_or(0),
        );
    }

    fn handle_filter_menu_key(&mut self, key: KeyCode) {
        let selected = self.filter_menu.as_mut().expect("filter menu is active");
        match key {
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1) % TrackFilter::OPTIONS.len();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                *selected = if *selected == 0 {
                    TrackFilter::OPTIONS.len() - 1
                } else {
                    *selected - 1
                };
            }
            KeyCode::Enter => {
                self.active_filter = TrackFilter::OPTIONS[*selected];
                self.filter_menu = None;
                self.state
                    .select((!self.visible_rows().is_empty()).then_some(0));
                self.status = Some(match self.active_filter {
                    Some(filter) => format!("Filter applied: {}", filter.label()),
                    None => "Filter cleared".into(),
                });
            }
            KeyCode::Esc => self.filter_menu = None,
            _ => {}
        }
    }

    fn handle_help_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') => self.help = None,
            KeyCode::Down | KeyCode::Char('j') => {
                let scroll = self
                    .help
                    .as_mut()
                    .expect("help is active while it is navigated");
                *scroll = (*scroll + 1).min(HELP_CONTROLS.len().saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let scroll = self
                    .help
                    .as_mut()
                    .expect("help is active while it is navigated");
                *scroll = scroll.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn enqueue_selected(&mut self) {
        let Some(selected) = self.selected_row() else {
            return;
        };
        if let LibraryRow::Track { album, track } = selected {
            let path = self.active_albums()[album].tracks[track].path.clone();
            if path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("m4a"))
            {
                self.status = Some("M4A files are already in the target format".into());
            } else if let Some(index) = self
                .conversion_queue
                .iter()
                .position(|queued| *queued == path)
            {
                self.conversion_queue.remove(index);
                self.status = Some("Removed track from the conversion queue".into());
            } else {
                self.conversion_queue.push(path);
                self.status = Some("Queued track for M4A conversion".into());
            }
            self.next();
            return;
        }
        let paths: Vec<_> = match selected {
            LibraryRow::Album(album) => self.active_albums()[album]
                .tracks
                .iter()
                .map(|track| track.path.clone())
                .collect(),
            LibraryRow::FolderAlbum(album) => self.folder_albums[album]
                .tracks
                .iter()
                .map(|track| track.path.clone())
                .collect(),
            LibraryRow::FolderGroup(group) => self.folder_groups[group]
                .albums
                .iter()
                .flat_map(|album| self.folder_albums[*album].tracks.iter())
                .map(|track| track.path.clone())
                .collect(),
            LibraryRow::Disc { album, disc } => self.active_albums()[album]
                .tracks
                .iter()
                .filter(|track| track.disc_number == disc)
                .map(|track| track.path.clone())
                .collect(),
            LibraryRow::Track { .. } => unreachable!("track rows are handled above"),
        };
        let eligible_paths: Vec<_> = paths
            .into_iter()
            .filter(|path| {
                !path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("m4a"))
            })
            .collect();
        if eligible_paths.is_empty() {
            self.status = Some("M4A files are already in the target format".into());
            return;
        }
        if eligible_paths
            .iter()
            .all(|path| self.conversion_queue.contains(path))
        {
            self.conversion_queue
                .retain(|queued| !eligible_paths.contains(queued));
            self.status = Some(format!(
                "Removed {} track(s) from the conversion queue",
                eligible_paths.len()
            ));
            return;
        }

        let mut queued = 0;
        let mut already_queued = 0;
        for path in eligible_paths {
            if self.conversion_queue.contains(&path) {
                already_queued += 1;
            } else {
                self.conversion_queue.push(path);
                queued += 1;
            }
        }
        self.status = Some(if already_queued == 0 {
            format!("Queued {queued} track(s) for M4A conversion")
        } else {
            format!("Queued {queued} track(s); {already_queued} already queued")
        });
    }

    fn selected_tracks(&self) -> Option<Vec<Track>> {
        match self.selected_row()? {
            LibraryRow::Album(album) => Some(self.active_albums()[album].tracks.clone()),
            LibraryRow::FolderAlbum(album) => Some(self.folder_albums[album].tracks.clone()),
            LibraryRow::Disc { album, disc } => Some(
                self.active_albums()[album]
                    .tracks
                    .iter()
                    .filter(|track| track.disc_number == disc)
                    .cloned()
                    .collect(),
            ),
            LibraryRow::Track { album, track } => {
                Some(vec![self.active_albums()[album].tracks[track].clone()])
            }
            LibraryRow::FolderGroup(_) => None,
        }
    }

    fn selected_album(&self) -> Option<&Album> {
        match self.selected_row()? {
            LibraryRow::Album(album)
            | LibraryRow::Disc { album, .. }
            | LibraryRow::Track { album, .. } => self.active_albums().get(album),
            LibraryRow::FolderAlbum(album) => self.folder_albums.get(album),
            LibraryRow::FolderGroup(_) => None,
        }
    }

    fn open_path_inspector(&mut self) {
        let Some(tracks) = self.selected_tracks() else {
            self.status = Some("Select an album, disc, or track to inspect its file path".into());
            return;
        };
        self.path_inspector = Some(PathInspector {
            paths: tracks.into_iter().map(|track| track.path).collect(),
            selected: 0,
            horizontal_offset: 0,
        });
    }

    fn open_artwork(&mut self, picker: &Picker) {
        let Some(tracks) = self.selected_tracks() else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        let picker = picker.clone();
        thread::spawn(move || {
            let result =
                artwork::prepare(tracks).and_then(|plan| ArtworkPreview::new(plan, &picker));
            let _ = sender.send(result);
        });
        self.artwork_receiver = Some(receiver);
        self.artwork_scroll = 0;
        self.artwork_dialog = Some(ArtworkDialog::Loading);
    }

    fn refresh_artwork(&mut self) {
        if let Some(receiver) = &self.artwork_receiver {
            match receiver.try_recv() {
                Ok(result) => {
                    self.artwork_receiver = None;
                    self.artwork_dialog = Some(match result {
                        Ok(preview) => ArtworkDialog::Ready(Box::new(preview)),
                        Err(error) => {
                            ArtworkDialog::Message(error.lines().map(str::to_owned).collect())
                        }
                    });
                }
                Err(TryRecvError::Disconnected) => {
                    self.artwork_receiver = None;
                    self.artwork_dialog = Some(ArtworkDialog::Message(vec![
                        "Artwork lookup stopped unexpectedly".into(),
                    ]));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(receiver) = &self.artwork_write_receiver {
            match receiver.try_recv() {
                Ok(results) => {
                    self.artwork_write_receiver = None;
                    self.artwork_dialog = Some(ArtworkDialog::Message(results));
                    self.rescan_preserving_browser_state();
                }
                Err(TryRecvError::Disconnected) => {
                    self.artwork_write_receiver = None;
                    self.artwork_dialog = Some(ArtworkDialog::Message(vec![
                        "Artwork writer stopped unexpectedly; inspect files before retrying".into(),
                    ]));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn handle_artwork(&mut self, key: KeyCode) {
        if matches!(self.artwork_dialog, Some(ArtworkDialog::Writing)) {
            return;
        }
        match key {
            KeyCode::Esc | KeyCode::Char('n') => {
                self.artwork_dialog = None;
                self.artwork_receiver = None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.artwork_scroll = (self.artwork_scroll + 1).min(self.artwork_scroll_max);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.artwork_scroll = self.artwork_scroll.saturating_sub(1)
            }
            KeyCode::Char('y') if matches!(self.artwork_dialog, Some(ArtworkDialog::Ready(_))) => {
                let Some(ArtworkDialog::Ready(preview)) = self.artwork_dialog.take() else {
                    return;
                };
                let plan = preview.plan;
                self.stop_playback();
                let (sender, receiver) = mpsc::channel();
                thread::spawn(move || {
                    let _ = sender.send(artwork::apply(plan));
                });
                self.artwork_write_receiver = Some(receiver);
                self.artwork_scroll = 0;
                self.artwork_dialog = Some(ArtworkDialog::Writing);
            }
            _ => {}
        }
    }

    fn open_musicbrainz_comparison(&mut self) {
        let Some(local) = self.selected_local_album_metadata() else {
            self.status = Some(
                "Select an album, disc, or track to compare its metadata with MusicBrainz".into(),
            );
            return;
        };
        let (sender, receiver) = mpsc::channel();
        let title = local.title.clone();
        let artist = local.artist.clone();
        thread::spawn(move || {
            let _ = sender.send(musicbrainz::find_album(&title, &artist));
        });
        self.status = None;
        self.musicbrainz_comparison = Some(MusicBrainzComparison::Loading(local));
        self.musicbrainz_receiver = Some(receiver);
    }

    fn selected_local_album_metadata(&self) -> Option<LocalAlbumMetadata> {
        let row = self.selected_row()?;
        let album = match row {
            LibraryRow::Album(index) => &self.active_albums()[index],
            LibraryRow::FolderAlbum(index) => &self.folder_albums[index],
            LibraryRow::Disc { album, .. } => &self.active_albums()[album],
            LibraryRow::Track { album, .. } => &self.active_albums()[album],
            LibraryRow::FolderGroup(_) => return None,
        };
        let target = match row {
            LibraryRow::Album(_) | LibraryRow::FolderAlbum(_) => MusicBrainzTarget::Album,
            LibraryRow::Disc { .. } => MusicBrainzTarget::Disc,
            LibraryRow::Track { .. } => MusicBrainzTarget::Track,
            LibraryRow::FolderGroup(_) => return None,
        };
        let tracks = self.selected_tracks()?;
        Some(LocalAlbumMetadata {
            title: album.title.clone(),
            artist: album.artist.clone(),
            genre: genre_summary(&tracks),
            release_date: album
                .tracks
                .first()
                .and_then(|track| track.release_date.clone()),
            track_count: album.tracks.len(),
            paths: tracks.into_iter().map(|track| track.path).collect(),
            target,
        })
    }

    fn refresh_musicbrainz_comparison(&mut self) {
        let Some(receiver) = &self.musicbrainz_receiver else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("MusicBrainz lookup stopped unexpectedly".into())
            }
        };
        self.musicbrainz_receiver = None;
        let Some(MusicBrainzComparison::Loading(local)) = self.musicbrainz_comparison.take() else {
            return;
        };
        self.musicbrainz_comparison = Some(match result {
            Ok(remote) => MusicBrainzComparison::Ready { local, remote },
            Err(error) => MusicBrainzComparison::Failed { local, error },
        });
    }

    fn handle_musicbrainz_comparison_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('m') => {
                self.musicbrainz_comparison = None;
            }
            KeyCode::Char('g') => self.apply_musicbrainz_genre(),
            _ => {}
        }
    }

    fn apply_musicbrainz_genre(&mut self) {
        let Some((genre, paths, target)) =
            self.musicbrainz_comparison
                .as_ref()
                .and_then(|comparison| match comparison {
                    MusicBrainzComparison::Ready {
                        local,
                        remote: Some(remote),
                    } => remote
                        .genres
                        .first()
                        .map(|genre| (genre.clone(), local.paths.clone(), local.target)),
                    _ => None,
                })
        else {
            return;
        };
        let failures: Vec<_> = paths
            .iter()
            .filter_map(|path| library::write_genre(path, &genre).err())
            .collect();
        let saved = paths.len() - failures.len();
        self.musicbrainz_comparison = None;
        if saved > 0 {
            self.rescan_preserving_browser_state();
        }
        self.status = Some(if failures.is_empty() {
            format!(
                "Applied MusicBrainz genre \"{genre}\" to selected {} ({} track(s))",
                target.label(),
                paths.len()
            )
        } else {
            format!(
                "Applied genre to {saved} track(s); {} write error(s): {}",
                failures.len(),
                failures[0]
            )
        });
    }

    fn handle_path_inspector_key(&mut self, key: KeyCode) {
        let inspector = self
            .path_inspector
            .as_mut()
            .expect("a path inspector is active while it is navigated");
        match key {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('i') => self.path_inspector = None,
            KeyCode::Down | KeyCode::Char('j') => {
                inspector.selected = (inspector.selected + 1).min(inspector.paths.len() - 1);
                inspector.horizontal_offset = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                inspector.selected = inspector.selected.saturating_sub(1);
                inspector.horizontal_offset = 0;
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let path_length = inspector.paths[inspector.selected]
                    .display()
                    .to_string()
                    .chars()
                    .count();
                inspector.horizontal_offset =
                    (inspector.horizontal_offset + 8).min(path_length.saturating_sub(1));
            }
            KeyCode::Left | KeyCode::Char('h') => {
                inspector.horizontal_offset = inspector.horizontal_offset.saturating_sub(8);
            }
            _ => {}
        }
    }

    fn rename_selected(&mut self) {
        let Some(multi_disc) = self.selected_album().map(album_has_multiple_discs) else {
            self.status = Some("Select an album, disc, or track to rename its file(s)".into());
            return;
        };
        let Some(tracks) = self.selected_tracks() else {
            self.status = Some("Select an album, disc, or track to rename its file(s)".into());
            return;
        };
        self.status = None;
        self.rename_preview = Some(build_rename_preview(tracks, multi_disc));
    }

    fn handle_rename_confirmation(&mut self, key: KeyCode) {
        match key {
            KeyCode::Char('y') | KeyCode::Char('Y') => self.apply_rename_preview(),
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                self.rename_preview = None;
                self.status = Some("Rename cancelled".into());
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let preview = self
                    .rename_preview
                    .as_mut()
                    .expect("a rename preview is active while it is navigated");
                preview.scroll = (preview.scroll + 1).min(preview.plans.len().saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let preview = self
                    .rename_preview
                    .as_mut()
                    .expect("a rename preview is active while it is navigated");
                preview.scroll = preview.scroll.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn apply_rename_preview(&mut self) {
        let preview = self
            .rename_preview
            .take()
            .expect("a rename preview is active before it can be applied");
        let mut renamed = 0;
        let mut skipped = preview.skipped_count();
        let mut renamed_paths = Vec::new();
        for plan in preview.plans {
            if plan.status != RenameStatus::Ready {
                continue;
            }
            let target = plan
                .target
                .expect("ready rename plans always include a target path");
            match std::fs::rename(&plan.source, &target) {
                Ok(()) => {
                    renamed_paths.push((plan.source, target));
                    renamed += 1;
                }
                Err(_) => skipped += 1,
            }
        }
        self.update_renamed_paths(&renamed_paths);
        if renamed > 0 {
            self.rescan_preserving_browser_state();
        }
        self.status = Some(match (renamed, skipped) {
            (0, 0) => "File names already match their disc/track numbers and titles".into(),
            (0, skipped) => format!("No tracks renamed; skipped {skipped}"),
            (renamed, 0) => format!("Renamed {renamed} track(s)"),
            (renamed, skipped) => format!("Renamed {renamed} track(s); skipped {skipped}"),
        });
    }

    fn update_renamed_paths(&mut self, renamed_paths: &[(PathBuf, PathBuf)]) {
        for (source, target) in renamed_paths {
            for album in &mut self.albums {
                for track in &mut album.tracks {
                    if track.path == *source {
                        track.path = target.clone();
                    }
                }
            }
            for album in &mut self.folder_albums {
                for track in &mut album.tracks {
                    if track.path == *source {
                        track.path = target.clone();
                    }
                }
            }
            for path in &mut self.conversion_queue {
                if path == source {
                    *path = target.clone();
                }
            }
            for completed in &mut self.completed_conversions {
                if completed.original == *source {
                    completed.original = target.clone();
                }
            }
            if let Some(playback) = &mut self.playback
                && playback.path == *source
            {
                playback.path = target.clone();
            }
        }
    }

    fn open_conversion_preview(&mut self) {
        if self.conversion_queue.is_empty() {
            self.status = Some("Conversion queue is empty".into());
            return;
        }
        self.status = None;
        self.conversion_preview =
            Some(build_conversion_preview(&self.root, &self.conversion_queue));
    }

    fn handle_conversion_preview(&mut self, key: KeyCode) {
        match key {
            KeyCode::Char('y') | KeyCode::Char('Y') => self.start_previewed_conversions(),
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                self.conversion_preview = None;
                self.status = Some("Conversion cancelled".into());
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let preview = self
                    .conversion_preview
                    .as_mut()
                    .expect("a conversion preview is active while it is navigated");
                preview.scroll = (preview.scroll + 1).min(preview.plans.len().saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let preview = self
                    .conversion_preview
                    .as_mut()
                    .expect("a conversion preview is active while it is navigated");
                preview.scroll = preview.scroll.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn start_previewed_conversions(&mut self) {
        let preview = self
            .conversion_preview
            .take()
            .expect("a conversion preview is active before it can be applied");
        let queued: Vec<_> = preview
            .plans
            .iter()
            .filter(|plan| plan.status == ConversionPlanStatus::Ready)
            .map(|plan| plan.source.clone())
            .collect();
        self.conversion_queue = preview
            .plans
            .into_iter()
            .filter(|plan| plan.status != ConversionPlanStatus::Ready)
            .map(|plan| plan.source)
            .collect();
        if queued.is_empty() {
            self.status = Some("No queued tracks can be converted; conflicts remain queued".into());
            return;
        }
        self.start_conversion_queue(queued);
    }

    fn start_conversion_queue(&mut self, queued: Vec<PathBuf>) {
        let total = queued.len();
        let root = self.root.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for source in queued {
                if sender
                    .send(ConversionUpdate::Started(source.clone()))
                    .is_err()
                {
                    break;
                }
                let result = conversion::convert(&root, &source);
                if sender
                    .send(ConversionUpdate::Finished { source, result })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.conversion_progress = Some(ConversionProgress {
            total,
            processed: 0,
            successful: 0,
            unsuccessful: 0,
            current_path: None,
            started_at: Instant::now(),
        });
        self.conversion_receiver = Some(receiver);
        self.conversion_successes.clear();
        self.conversion_failures.clear();
        self.conversion_result = None;
        self.status = None;
    }

    fn refresh_conversion(&mut self) {
        let Some(receiver) = &self.conversion_receiver else {
            return;
        };
        let mut results = Vec::new();
        let mut finished = false;
        loop {
            match receiver.try_recv() {
                Ok(result) => results.push(result),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
        for result in results {
            let progress = self
                .conversion_progress
                .as_mut()
                .expect("conversion progress exists while receiving results");
            match result {
                ConversionUpdate::Started(path) => progress.current_path = Some(path),
                ConversionUpdate::Finished { source, result } => {
                    progress.processed += 1;
                    progress.current_path = None;
                    match result {
                        Ok(completed) => {
                            self.completed_conversions.push(completed.clone());
                            self.conversion_successes.push(completed);
                            progress.successful += 1;
                        }
                        Err(error) => {
                            self.conversion_queue.push(source.clone());
                            self.conversion_failures
                                .push(ConversionFailure { source, error });
                            progress.unsuccessful += 1;
                        }
                    }
                }
            }
        }
        if finished {
            let progress = self
                .conversion_progress
                .take()
                .expect("conversion progress exists when worker finishes");
            self.conversion_receiver = None;
            self.rescan();
            self.conversion_result = Some(ConversionResult {
                successful: std::mem::take(&mut self.conversion_successes),
                failures: std::mem::take(&mut self.conversion_failures),
                remaining_queued: self.conversion_queue.len(),
                scroll: 0,
            });
            self.status = Some(format!(
                "Converted and verified {} track(s); {} remain queued",
                progress.successful,
                self.conversion_queue.len()
            ));
        }
    }

    fn handle_conversion_result(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('C') => self.conversion_result = None,
            KeyCode::Down | KeyCode::Char('j') => {
                let result = self
                    .conversion_result
                    .as_mut()
                    .expect("a conversion result is active while it is navigated");
                result.scroll = (result.scroll + 1).min(result.total().saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let result = self
                    .conversion_result
                    .as_mut()
                    .expect("a conversion result is active while it is navigated");
                result.scroll = result.scroll.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn request_delete_originals(&mut self) {
        if self.completed_conversions.is_empty() {
            self.status = Some("No verified conversions are available to delete".into());
            return;
        }
        self.delete_confirmation = Some(0);
    }

    fn handle_delete_confirmation(&mut self, key: KeyCode) {
        match key {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let mut deleted = 0;
                let mut retained = Vec::new();
                for completed in std::mem::take(&mut self.completed_conversions) {
                    if conversion::verify_output(&completed.output).is_ok() {
                        match std::fs::remove_file(&completed.original) {
                            Ok(()) => deleted += 1,
                            Err(error) => {
                                self.status = Some(format!(
                                    "Could not delete {}: {error}",
                                    completed.original.display()
                                ));
                                retained.push(completed);
                            }
                        }
                    } else {
                        retained.push(completed);
                    }
                }
                self.completed_conversions = retained;
                self.delete_confirmation = None;
                self.rescan();
                self.status = Some(format!(
                    "Deleted {deleted} original track(s) after verification"
                ));
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                self.delete_confirmation = None;
                self.status = Some("Original files kept".into());
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let scroll = self
                    .delete_confirmation
                    .as_mut()
                    .expect("a deletion preview is active while it is navigated");
                *scroll = (*scroll + 1).min(self.completed_conversions.len().saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let scroll = self
                    .delete_confirmation
                    .as_mut()
                    .expect("a deletion preview is active while it is navigated");
                *scroll = scroll.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn open_editor(&mut self) {
        let Some(selected) = self.selected_row() else {
            return;
        };
        let editor = match selected {
            LibraryRow::Album(album_index) | LibraryRow::FolderAlbum(album_index) => {
                let album = &self.active_albums()[album_index];
                let first = album
                    .tracks
                    .first()
                    .expect("displayed albums always contain at least one track");
                let edit_disc = !album_has_multiple_discs(album);
                let mut values = vec![
                    album.artist.clone(),
                    album.title.clone(),
                    first.genre.clone().unwrap_or_default(),
                ];
                if edit_disc {
                    values.extend([
                        optional_number(first.disc_number),
                        optional_number(first.disc_total),
                        first.disc_subtitle.clone().unwrap_or_default(),
                    ]);
                }
                values.push(first.release_date.clone().unwrap_or_default());
                metadata_editor(
                    EditorTarget::Album {
                        album: album_index,
                        edit_disc,
                    },
                    values,
                )
            }
            LibraryRow::FolderGroup(_) => {
                self.status = Some(
                    "Expand a grouping folder and select an album, disc, or track to edit".into(),
                );
                return;
            }
            LibraryRow::Disc { album, disc } => {
                let album_data = &self.active_albums()[album];
                let first = first_track_for_disc(album_data, disc)
                    .expect("displayed disc rows always contain at least one track");
                metadata_editor(
                    EditorTarget::Disc { album, disc },
                    vec![
                        album_data.title.clone(),
                        first.genre.clone().unwrap_or_default(),
                        optional_number(first.disc_number),
                        optional_number(first.disc_total),
                        first.disc_subtitle.clone().unwrap_or_default(),
                        first.release_date.clone().unwrap_or_default(),
                    ],
                )
            }
            LibraryRow::Track {
                album,
                track: track_index,
            } => {
                let track = &self.active_albums()[album].tracks[track_index];
                metadata_editor(
                    EditorTarget::Track {
                        album,
                        track: track_index,
                    },
                    vec![
                        track.title.clone(),
                        track.artist.clone(),
                        track.album.clone(),
                        track.genre.clone().unwrap_or_default(),
                        optional_number(track.track_number),
                        optional_number(track.disc_number),
                        optional_number(track.disc_total),
                        track.disc_subtitle.clone().unwrap_or_default(),
                        track.release_date.clone().unwrap_or_default(),
                    ],
                )
            }
        };
        self.status = None;
        self.editor = Some(editor);
    }

    fn handle_paste(&mut self, text: String) {
        if let Some(editor) = &mut self.editor {
            editor.insert(&single_line_paste(text));
        } else if let Some(search) = &mut self.search_input {
            search.push_str(&single_line_paste(text));
        }
    }

    fn handle_editor_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Enter {
            self.save_editor();
            return;
        }
        let editor = self.editor.as_mut().expect("editor is active");
        match key.code {
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                let value = editor.values[editor.active_field].as_str();
                if let Err(error) =
                    execute!(io::stdout(), CopyToClipboard::to_clipboard_from(value))
                {
                    editor.validation_error = Some(format!("Could not copy field: {error}"));
                }
            }
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                editor.insert(character.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Backspace => {
                editor.backspace();
                editor.validation_error = None;
            }
            KeyCode::Delete => {
                editor.delete();
                editor.validation_error = None;
            }
            KeyCode::Left => editor.move_cursor_left(),
            KeyCode::Right => editor.move_cursor_right(),
            KeyCode::Tab | KeyCode::Down => editor.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => editor.move_focus(-1),
            KeyCode::Esc => self.editor = None,
            _ => {}
        }
    }

    fn save_editor(&mut self) {
        let mut editor = self.editor.take().expect("editor is active");
        if !library::is_valid_release_date(editor.release_date()) {
            editor.active_field = editor
                .field_index("Release date")
                .expect("every metadata editor has a release date field");
            editor.validation_error =
                Some("Could not save: release date must use YYYY, YYYY-MM, or YYYY-MM-DD.".into());
            self.editor = Some(editor);
            return;
        }
        let parsed_disc = match parse_disc_editor_fields(&editor) {
            Ok(disc) => disc,
            Err(error) => {
                editor.active_field = editor
                    .field_index(error.field)
                    .expect("disc validation errors point to a visible field");
                editor.validation_error = Some(format!("Could not save: {}", error.message));
                self.editor = Some(editor);
                return;
            }
        };
        let parsed_track_number = match editor.value("Track number") {
            None => None,
            Some(value) => match parse_optional_positive_number(value, "track number") {
                Ok(number) => Some(number),
                Err(error) => {
                    editor.active_field = editor
                        .field_index("Track number")
                        .expect("track number validation points to a visible field");
                    editor.validation_error = Some(format!("Could not save: {error}"));
                    self.editor = Some(editor);
                    return;
                }
            },
        };
        let result = match editor.target {
            EditorTarget::Album { album, .. } => {
                let paths: Vec<_> = self.active_albums()[album]
                    .tracks
                    .iter()
                    .map(|track| track.path.clone())
                    .collect();
                let album_artist = editor
                    .value("Album artist")
                    .expect("album editors include an album artist");
                let failures: Vec<_> = paths
                    .iter()
                    .filter_map(|path| {
                        write_editor_metadata(
                            path,
                            &editor,
                            None,
                            None,
                            Some(album_artist),
                            None,
                            parsed_disc,
                        )
                        .err()
                    })
                    .collect();
                if failures.is_empty() {
                    format!("Saved album metadata for {} tracks", paths.len())
                } else {
                    format!(
                        "Saved with {} write error(s): {}",
                        failures.len(),
                        failures[0]
                    )
                }
            }
            EditorTarget::Disc { album, disc } => {
                let paths: Vec<_> = self.active_albums()[album]
                    .tracks
                    .iter()
                    .filter(|track| track.disc_number == disc)
                    .map(|track| track.path.clone())
                    .collect();
                let failures: Vec<_> = paths
                    .iter()
                    .filter_map(|path| {
                        write_editor_metadata(path, &editor, None, None, None, None, parsed_disc)
                            .err()
                    })
                    .collect();
                if failures.is_empty() {
                    format!("Saved disc metadata for {} tracks", paths.len())
                } else {
                    format!(
                        "Saved with {} write error(s): {}",
                        failures.len(),
                        failures[0]
                    )
                }
            }
            EditorTarget::Track { album, track } => {
                let path = self.active_albums()[album].tracks[track].path.clone();
                match write_editor_metadata(
                    &path,
                    &editor,
                    editor.value("Title"),
                    editor.value("Artist"),
                    None,
                    parsed_track_number,
                    parsed_disc,
                ) {
                    Ok(()) => "Saved track metadata".into(),
                    Err(error) => format!("Could not save: {error}"),
                }
            }
        };
        self.rescan_preserving_browser_state();
        self.status = Some(result);
    }

    fn next(&mut self) {
        let row_count = self.visible_rows().len();
        if row_count > 0 {
            self.state.select(Some(
                self.state
                    .selected()
                    .map_or(0, |index| (index + 1) % row_count),
            ));
        }
    }

    fn refresh_playback(&mut self) {
        let finished = self
            .playback
            .as_mut()
            .is_some_and(|playback| playback.child.try_wait().ok().flatten().is_some());
        if finished {
            self.play_next_track();
        }
    }

    fn toggle_playback_selected(&mut self) {
        if self.playback.is_some() {
            self.stop_playback();
            self.status = Some("Playback stopped".into());
            return;
        }
        let Some(LibraryRow::Track { album, track }) = self.selected_row() else {
            self.status = Some("Select a track to play it".into());
            return;
        };
        let queue = playback_queue(&self.active_albums()[album].tracks, track);
        let first_track = queue[0].clone();
        let next_track = 1 % queue.len();
        match start_playback(&first_track.path) {
            Ok(child) => {
                self.playback = Some(Playback {
                    path: first_track.path,
                    title: first_track.title,
                    child,
                    started_at: Instant::now(),
                    queue,
                    next_track,
                });
                self.status = Some("Playing album track list · Space stops".into());
            }
            Err(error) => self.status = Some(format!("Could not start playback: {error}")),
        }
    }

    fn play_next_track(&mut self) {
        let mut playback = self
            .playback
            .take()
            .expect("a playback queue is active when advancing it");
        let mut failures = 0;
        while failures < playback.queue.len() {
            let track = playback.queue[playback.next_track].clone();
            playback.next_track = (playback.next_track + 1) % playback.queue.len();
            match start_playback(&track.path) {
                Ok(child) => {
                    playback.path = track.path;
                    playback.title = track.title;
                    playback.child = child;
                    playback.started_at = Instant::now();
                    self.playback = Some(playback);
                    return;
                }
                Err(_) => failures += 1,
            }
        }
        self.status = Some("Playback stopped: none of the remaining tracks could be played".into());
    }

    fn stop_playback(&mut self) {
        if let Some(mut playback) = self.playback.take() {
            let _ = playback.child.kill();
            let _ = playback.child.wait();
        }
    }

    fn previous(&mut self) {
        let row_count = self.visible_rows().len();
        if row_count > 0 {
            self.state
                .select(Some(self.state.selected().map_or(0, |index| {
                    if index == 0 { row_count - 1 } else { index - 1 }
                })));
        }
    }

    fn visible_rows(&self) -> Vec<LibraryRow> {
        match self.view_mode {
            ViewMode::AlbumMetadata => self
                .albums
                .iter()
                .enumerate()
                .filter(|(_, album)| self.album_matches(album))
                .flat_map(|(album_index, album)| {
                    let mut rows = vec![LibraryRow::Album(album_index)];
                    if self.expanded_albums.contains(&album_index)
                        || self.album_has_matching_track_artist(album)
                    {
                        self.append_album_children(&mut rows, album_index, album);
                    }
                    rows
                })
                .collect(),
            ViewMode::Folders => self
                .folder_groups
                .iter()
                .enumerate()
                .filter(|(_, group)| {
                    group
                        .albums
                        .iter()
                        .any(|album| self.album_matches(&self.folder_albums[*album]))
                })
                .flat_map(|(group_index, group)| {
                    let mut rows = vec![LibraryRow::FolderGroup(group_index)];
                    if self.expanded_folder_groups.contains(&group_index) || self.search.is_some() {
                        for album_index in group
                            .albums
                            .iter()
                            .copied()
                            .filter(|album| self.album_matches(&self.folder_albums[*album]))
                        {
                            rows.push(LibraryRow::FolderAlbum(album_index));
                            if self.expanded_albums.contains(&album_index)
                                || self.album_has_matching_track_artist(
                                    &self.folder_albums[album_index],
                                )
                            {
                                self.append_album_children(
                                    &mut rows,
                                    album_index,
                                    &self.folder_albums[album_index],
                                );
                            }
                        }
                    }
                    rows
                })
                .collect(),
        }
    }

    fn append_album_children(&self, rows: &mut Vec<LibraryRow>, album_index: usize, album: &Album) {
        if !album_has_multiple_discs(album) {
            rows.extend(
                (0..album.tracks.len())
                    .filter(|track| self.track_matches_filter(&album.tracks[*track]))
                    .map(|track| LibraryRow::Track {
                        album: album_index,
                        track,
                    }),
            );
            return;
        }

        for disc in album_disc_keys(album) {
            let matching_tracks: Vec<_> = album
                .tracks
                .iter()
                .enumerate()
                .filter(|(_, track)| track.disc_number == disc && self.track_matches_filter(track))
                .map(|(index, _)| index)
                .collect();
            if matching_tracks.is_empty() {
                continue;
            }
            rows.push(LibraryRow::Disc {
                album: album_index,
                disc,
            });
            if self.expanded_discs.contains(&(album_index, disc))
                || self.disc_has_matching_track_artist(album, disc)
            {
                rows.extend(matching_tracks.into_iter().map(|track| LibraryRow::Track {
                    album: album_index,
                    track,
                }));
            }
        }
    }

    fn album_matches_search(&self, album: &Album) -> bool {
        let Some(search) = &self.search else {
            return true;
        };
        search_matches(search, &album.title)
            || search_matches(search, &album.artist)
            || album
                .group
                .as_ref()
                .is_some_and(|group| search_matches(search, group))
            || self.album_has_matching_track_artist(album)
    }

    fn album_has_matching_track_artist(&self, album: &Album) -> bool {
        self.search.as_ref().is_some_and(|search| {
            album
                .tracks
                .iter()
                .any(|track| search_matches(search, &track.artist))
        })
    }

    fn disc_has_matching_track_artist(&self, album: &Album, disc: Option<u32>) -> bool {
        self.search.as_ref().is_some_and(|search| {
            album
                .tracks
                .iter()
                .any(|track| track.disc_number == disc && search_matches(search, &track.artist))
        })
    }

    fn album_matches(&self, album: &Album) -> bool {
        self.album_matches_search(album)
            && album
                .tracks
                .iter()
                .any(|track| self.track_matches_filter(track))
    }

    fn track_matches_filter(&self, track: &Track) -> bool {
        match self.active_filter {
            None => true,
            Some(TrackFilter::NoReleaseDate) => track.release_date.is_none(),
            Some(TrackFilter::NoGenre) => track.genre.is_none(),
            Some(TrackFilter::NoArtwork) => !track.has_embedded_artwork,
            Some(TrackFilter::New) => track_is_new(track),
        }
    }

    fn open_search(&mut self) {
        self.search_input = Some(String::new());
    }

    fn clear_search(&mut self) -> bool {
        if self.search.take().is_none() {
            return false;
        }
        self.state
            .select((!self.visible_rows().is_empty()).then_some(0));
        true
    }

    fn handle_search_key(&mut self, key: KeyCode) {
        let input = self.search_input.as_mut().expect("search mode is active");
        match key {
            KeyCode::Char(character) => input.push(character),
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Esc => self.search_input = None,
            KeyCode::Enter => {
                self.search = (!input.trim().is_empty()).then(|| input.trim().to_lowercase());
                self.search_input = None;
                self.state
                    .select((!self.visible_rows().is_empty()).then_some(0));
            }
            _ => {}
        }
    }

    fn expand_selected_album(&mut self) {
        match self.selected_row() {
            Some(LibraryRow::Album(album) | LibraryRow::FolderAlbum(album)) => {
                self.expanded_albums.insert(album);
            }
            Some(LibraryRow::Disc { album, disc }) => {
                self.expanded_discs.insert((album, disc));
            }
            Some(LibraryRow::FolderGroup(group)) => {
                self.expanded_folder_groups.insert(group);
            }
            _ => {}
        }
    }

    fn toggle_selected_album(&mut self) {
        match self.selected_row() {
            Some(LibraryRow::Album(album) | LibraryRow::FolderAlbum(album)) => {
                if !self.expanded_albums.remove(&album) {
                    self.expanded_albums.insert(album);
                }
            }
            Some(LibraryRow::Disc { album, disc }) => {
                if !self.expanded_discs.remove(&(album, disc)) {
                    self.expanded_discs.insert((album, disc));
                }
            }
            Some(LibraryRow::FolderGroup(group)) if !self.expanded_folder_groups.remove(&group) => {
                self.expanded_folder_groups.insert(group);
            }
            Some(LibraryRow::FolderGroup(_)) => {}
            _ => {}
        }
    }

    fn collapse_selected_album(&mut self) {
        let Some(selected) = self.selected_row() else {
            return;
        };
        match selected {
            LibraryRow::FolderGroup(group) => {
                self.expanded_folder_groups.remove(&group);
            }
            LibraryRow::Disc { album, disc } => {
                if self.expanded_discs.remove(&(album, disc)) {
                    return;
                }
                self.collapse_album_and_select(album);
            }
            LibraryRow::Track { album, track }
                if album_has_multiple_discs(&self.active_albums()[album]) =>
            {
                let disc = self.active_albums()[album].tracks[track].disc_number;
                self.expanded_discs.remove(&(album, disc));
                if let Some(disc_row) = self.visible_rows().iter().position(|row| {
                    matches!(row, LibraryRow::Disc { album: row_album, disc: row_disc }
                        if *row_album == album && *row_disc == disc)
                }) {
                    self.state.select(Some(disc_row));
                }
            }
            LibraryRow::Album(album)
            | LibraryRow::FolderAlbum(album)
            | LibraryRow::Track { album, .. } => self.collapse_album_and_select(album),
        }
    }

    fn collapse_album_and_select(&mut self, album: usize) {
        if let Some(album_row) = self
            .visible_rows()
            .iter()
            .position(|row| {
                matches!(row, LibraryRow::Album(index) | LibraryRow::FolderAlbum(index) if *index == album)
            })
        {
            self.expanded_albums.remove(&album);
            self.expanded_discs
                .retain(|(expanded_album, _)| *expanded_album != album);
            self.state.select(Some(album_row));
        }
    }

    fn selected_row(&self) -> Option<LibraryRow> {
        self.state
            .selected()
            .and_then(|selected| self.visible_rows().get(selected).copied())
    }
}

fn search_matches(search: &str, value: &str) -> bool {
    value.to_lowercase().contains(search)
}

fn search_match_style(matches: bool) -> Style {
    if matches {
        Style::default()
            .fg(Color::Black)
            .bg(EMPHASIS)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    }
}

fn album_disc_keys(album: &Album) -> Vec<Option<u32>> {
    let mut discs: Vec<_> = album
        .tracks
        .iter()
        .map(|track| track.disc_number)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    discs.sort_by_key(|disc| disc.unwrap_or(u32::MAX));
    discs
}

fn album_has_multiple_discs(album: &Album) -> bool {
    album_disc_keys(album).len() > 1
        || album
            .tracks
            .iter()
            .any(|track| track.disc_total.is_some_and(|total| total > 1))
}

fn album_disc_count(album: &Album) -> usize {
    let tagged_total = album
        .tracks
        .iter()
        .filter_map(|track| track.disc_total)
        .max()
        .unwrap_or(0) as usize;
    tagged_total.max(album_disc_keys(album).len())
}

fn first_track_for_disc(album: &Album, disc: Option<u32>) -> Option<&Track> {
    album.tracks.iter().find(|track| track.disc_number == disc)
}

fn group_by_album(tracks: Vec<Track>) -> Vec<Album> {
    let mut albums: Vec<Album> = Vec::new();
    for track in tracks {
        if let Some(album) = albums.iter_mut().find(|album| album.title == track.album) {
            if album.artist != track.album_artist {
                album.artist = "Various Artists".into();
            }
            album.tracks.push(track);
        } else {
            albums.push(Album {
                group: None,
                artist: track.album_artist.clone(),
                title: track.album.clone(),
                tracks: vec![track],
            });
        }
    }
    sort_album_tracks(&mut albums);
    albums
}

fn group_by_folder(root: &Path, tracks: Vec<Track>) -> Vec<Album> {
    let mut albums: Vec<Album> = Vec::new();
    for track in tracks {
        let album_path = track.path.parent().unwrap_or(root);
        let artist_path = album_path.parent().unwrap_or(root);
        let group_path = artist_path.parent().unwrap_or(root);
        let album_name = folder_name(album_path, "Unknown album folder");
        let artist_name = folder_name(artist_path, "Unknown artist folder");
        let group_name = group_path
            .strip_prefix(root)
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .map(|path| path.display().to_string());

        if let Some(album) = albums.iter_mut().find(|album| {
            album.group == group_name && album.artist == artist_name && album.title == album_name
        }) {
            album.tracks.push(track);
        } else {
            albums.push(Album {
                group: group_name,
                artist: artist_name,
                title: album_name,
                tracks: vec![track],
            });
        }
    }
    sort_album_tracks(&mut albums);
    albums.sort_by(|left, right| {
        left.group
            .cmp(&right.group)
            .then(left.artist.cmp(&right.artist))
            .then(left.title.cmp(&right.title))
    });
    albums
}

fn folder_groups(albums: &[Album]) -> Vec<FolderGroup> {
    let mut groups: Vec<FolderGroup> = Vec::new();
    for (album_index, album) in albums.iter().enumerate() {
        let title = album.group.clone().unwrap_or_else(|| "Library root".into());
        if let Some(group) = groups.iter_mut().find(|group| group.title == title) {
            group.albums.push(album_index);
        } else {
            groups.push(FolderGroup {
                title,
                albums: vec![album_index],
            });
        }
    }
    groups
}

fn folder_name(path: &Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

fn sort_album_tracks(albums: &mut [Album]) {
    for album in albums {
        album.tracks.sort_by(|left, right| {
            left.disc_number
                .unwrap_or(u32::MAX)
                .cmp(&right.disc_number.unwrap_or(u32::MAX))
                .then(
                    left.track_number
                        .unwrap_or(u32::MAX)
                        .cmp(&right.track_number.unwrap_or(u32::MAX)),
                )
                .then(left.title.cmp(&right.title))
        });
    }
}

fn track_is_new(track: &Track) -> bool {
    const TWO_WEEKS: Duration = Duration::from_secs(14 * 24 * 60 * 60);
    std::fs::metadata(&track.path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age <= TWO_WEEKS)
}

fn truncate_to_width(text: &str, width: usize) -> String {
    if Line::raw(text).width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".into();
    }
    let mut shortened = String::new();
    for character in text.chars() {
        let character_width = Line::raw(character.to_string()).width();
        if Line::raw(&shortened).width() + character_width + 1 > width {
            break;
        }
        shortened.push(character);
    }
    shortened.push('…');
    shortened
}

fn compact_header_path(path: &Path, width: usize) -> String {
    let compact = compact_preview_path(path);
    if Line::raw(&compact).width() <= width {
        return compact;
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_else(|| path.to_str().unwrap_or("Library"));
    truncate_to_width(&format!("…/{filename}"), width)
}

fn wrap_header_tokens(tokens: Vec<String>, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for token in tokens {
        let token = truncate_to_width(&token, width);
        let candidate = if current.is_empty() {
            token.clone()
        } else {
            format!("{current} · {token}")
        };
        if !current.is_empty() && Line::raw(&candidate).width() > width {
            lines.push(current);
            current = token;
        } else {
            current = candidate;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn render(frame: &mut Frame, app: &mut App) {
    let view_mode = app.view_mode;
    let (album_count, track_count, total_bytes) = {
        let active_albums = app.active_albums();
        (
            active_albums.len(),
            active_albums
                .iter()
                .map(|album| album.tracks.len())
                .sum::<usize>(),
            active_albums
                .iter()
                .flat_map(|album| &album.tracks)
                .map(|track| track.bytes)
                .sum::<u64>(),
        )
    };
    let view_label = match view_mode {
        ViewMode::AlbumMetadata => "albums",
        ViewMode::Folders => "folder albums",
    };
    let summary = if app.search.is_some() || app.active_filter.is_some() {
        let (visible_albums, visible_tracks, visible_bytes) = app.visible_library_totals();
        format!(
            "{visible_albums}/{album_count} {view_label} · {visible_tracks}/{track_count} tracks · {}/{} · {} unreadable",
            format_bytes(visible_bytes),
            format_bytes(total_bytes),
            app.unreadable
        )
    } else {
        format!(
            "{album_count} {view_label} · {track_count} tracks · {} · {} unreadable",
            format_bytes(total_bytes),
            app.unreadable
        )
    };
    let content_width = frame.area().width.saturating_sub(2) as usize;
    let mut state_tokens = vec![match view_mode {
        ViewMode::AlbumMetadata => "VIEW: Albums".into(),
        ViewMode::Folders => "VIEW: Folders".into(),
    }];
    if let Some(playback) = &app.playback {
        let title_width = content_width.saturating_sub(10).min(36);
        state_tokens.push(format!(
            "PLAYING: {}",
            marquee(&playback.title, title_width, playback.started_at.elapsed())
        ));
    }
    if !app.conversion_queue.is_empty() {
        state_tokens.push(format!("QUEUE: {}", app.conversion_queue.len()));
    }
    if let Some(search) = &app.search {
        state_tokens.push(format!(
            "SEARCH: {}",
            truncate_to_width(search, content_width.saturating_sub(8).min(36))
        ));
    }
    if let Some(filter) = app.active_filter {
        state_tokens.push(format!("FILTER: {}", filter.label()));
    }
    let mut header_lines = vec![
        Line::raw(format!(
            "LIBRARY: {}",
            compact_header_path(&app.root, content_width.saturating_sub(9))
        )),
        Line::raw(truncate_to_width(&summary, content_width)),
    ];
    let state_style = if app.search.is_some() {
        let pulse_is_bright = (app.started_at.elapsed().as_millis() / 650).is_multiple_of(2);
        Style::default()
            .fg(Color::Black)
            .bg(if pulse_is_bright { WARNING } else { EMPHASIS })
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    };
    header_lines.extend(
        wrap_header_tokens(state_tokens, content_width)
            .into_iter()
            .map(|line| Line::styled(line, state_style)),
    );
    let header_height = (header_lines.len() as u16 + 2).min(frame.area().height);
    let [header_area, table_area, footer_area] = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(4),
        Constraint::Length(3),
    ])
    .areas(frame.area());
    frame.render_widget(
        Paragraph::new(header_lines)
            .block(Block::default().borders(Borders::ALL).title(" Mausiker ")),
        header_area,
    );

    let visible_rows = app.visible_rows();
    let playback = app
        .playback
        .as_ref()
        .map(|playback| (playback.path.clone(), playback.started_at));
    let albums = match view_mode {
        ViewMode::AlbumMetadata => &app.albums,
        ViewMode::Folders => &app.folder_albums,
    };
    let composer_width = composer_column_width(visible_rows.iter().filter_map(|row| {
        if let LibraryRow::Track { album, track } = row {
            albums[*album].tracks[*track].composer.as_deref()
        } else {
            None
        }
    }));
    let composer_header = if composer_width == 1 { "-" } else { "Composer" };
    let header = Row::new(match view_mode {
        ViewMode::AlbumMetadata => [
            "Title",
            "Artist",
            composer_header,
            "Tracks",
            "Year",
            "Length",
            "Formats",
            "Size",
        ],
        ViewMode::Folders => [
            "Album folder",
            "Artist folder",
            composer_header,
            "Tracks",
            "Year",
            "Length",
            "Formats",
            "Size",
        ],
    })
    .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let folder_groups = &app.folder_groups;
    let expanded_albums = &app.expanded_albums;
    let expanded_discs = &app.expanded_discs;
    let expanded_folder_groups = &app.expanded_folder_groups;
    let queued_paths = &app.conversion_queue;
    let search = app.search.clone();
    let rows = visible_rows.into_iter().map(|row| match row {
        LibraryRow::FolderGroup(group_index) => {
            let group = &folder_groups[group_index];
            let group_matches = search
                .as_deref()
                .is_some_and(|search| search_matches(search, &group.title));
            let marker = if expanded_folder_groups.contains(&group_index) || search.is_some() {
                "▼"
            } else {
                "▶"
            };
            Row::new([
                Cell::from(format!("{marker} [FOLDER] {}", group.title))
                    .style(search_match_style(group_matches)),
                Cell::from(""),
                Cell::from(""),
                Cell::from(format!("{} albums", group.albums.len())),
                Cell::from(""),
                Cell::from(""),
                Cell::from(""),
                Cell::from(""),
            ])
            .style(Style::default().fg(STRUCTURE).add_modifier(Modifier::BOLD))
        }
        LibraryRow::Album(album_index) | LibraryRow::FolderAlbum(album_index) => {
            let album = &albums[album_index];
            let title_matches = search
                .as_deref()
                .is_some_and(|search| search_matches(search, &album.title));
            let artist_matches = search
                .as_deref()
                .is_some_and(|search| search_matches(search, &album.artist));
            let has_matching_track_artist = search.as_deref().is_some_and(|search| {
                album
                    .tracks
                    .iter()
                    .any(|track| search_matches(search, &track.artist))
            });
            let marker = if expanded_albums.contains(&album_index) || has_matching_track_artist {
                "▼"
            } else {
                "▶"
            };
            Row::new([
                Cell::from(format!("{marker} [ALBUM] {}", album.title))
                    .style(search_match_style(title_matches)),
                Cell::from(album.artist.clone()).style(search_match_style(artist_matches)),
                Cell::from(""),
                Cell::from(if album_has_multiple_discs(album) {
                    format!(
                        "{} discs · {} tracks",
                        album_disc_count(album),
                        album.tracks.len()
                    )
                } else {
                    format!("{} tracks", album.tracks.len())
                }),
                Cell::from(
                    album
                        .tracks
                        .first()
                        .and_then(|track| track.release_date.as_deref())
                        .map(format_release_year)
                        .unwrap_or("—"),
                ),
                Cell::from(
                    album_duration(&album.tracks)
                        .map(format_duration)
                        .unwrap_or_else(|| "—".into()),
                ),
                Cell::from(album_format_summary(&album.tracks)),
                Cell::from(format_bytes(
                    album.tracks.iter().map(|track| track.bytes).sum(),
                )),
            ])
            .style(Style::default().fg(EMPHASIS).add_modifier(Modifier::BOLD))
        }
        LibraryRow::Disc {
            album: album_index,
            disc,
        } => {
            let album = &albums[album_index];
            let disc_tracks: Vec<_> = album
                .tracks
                .iter()
                .filter(|track| track.disc_number == disc)
                .collect();
            let first = disc_tracks
                .first()
                .expect("displayed disc rows always contain tracks");
            let marker = if expanded_discs.contains(&(album_index, disc)) {
                "▼"
            } else {
                "▶"
            };
            let number = disc.map_or_else(|| "?".into(), |number| number.to_string());
            let total = first
                .disc_total
                .map_or_else(String::new, |total| format!("/{total}"));
            let subtitle = first
                .disc_subtitle
                .as_deref()
                .map_or_else(String::new, |subtitle| format!(" — {subtitle}"));
            Row::new([
                Cell::from(format!("  {marker} [DISC {number}{total}]{subtitle}")),
                Cell::from(""),
                Cell::from(""),
                Cell::from(format!("{} tracks", disc_tracks.len())),
                Cell::from(
                    first
                        .release_date
                        .as_deref()
                        .map(format_release_year)
                        .unwrap_or("—"),
                ),
                Cell::from(
                    album_duration_from_refs(&disc_tracks)
                        .map(format_duration)
                        .unwrap_or_else(|| "—".into()),
                ),
                Cell::from(album_format_summary_from_refs(&disc_tracks)),
                Cell::from(format_bytes(
                    disc_tracks.iter().map(|track| track.bytes).sum(),
                )),
            ])
            .style(Style::default().fg(STRUCTURE).add_modifier(Modifier::BOLD))
        }
        LibraryRow::Track { album, track } => {
            let album_data = &albums[album];
            let track = &album_data.tracks[track];
            let is_queued = queued_paths.contains(&track.path);
            let artist_matches = search
                .as_deref()
                .is_some_and(|search| search_matches(search, &track.artist));
            let queue_indicator = if is_queued { "[Q] " } else { "    " };
            let playing_indicator = if let Some((playing_path, started_at)) = &playback {
                if playing_path == &track.path {
                    animated_wave(started_at.elapsed())
                } else {
                    "  "
                }
            } else {
                "  "
            };
            let tree_prefix = if album_has_multiple_discs(album_data) {
                "    └─"
            } else {
                "└─"
            };
            Row::new([
                Cell::from(format!(
                    "{playing_indicator}{tree_prefix} {queue_indicator}{}  {}",
                    track
                        .track_number
                        .map(|number| format!("{number:02}"))
                        .unwrap_or_else(|| "--".into()),
                    track.title
                ))
                .style(if is_queued {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                }),
                Cell::from(track.artist.clone()).style(search_match_style(artist_matches)),
                Cell::from(track.composer.clone().unwrap_or_else(|| "-".into())),
                Cell::from(""),
                Cell::from(
                    track
                        .release_date
                        .as_deref()
                        .map(format_release_year)
                        .unwrap_or("—"),
                ),
                Cell::from(
                    track
                        .duration
                        .map(format_duration)
                        .unwrap_or_else(|| "—".into()),
                ),
                Cell::from(
                    track
                        .path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .unwrap_or("?")
                        .to_uppercase(),
                ),
                Cell::from(format_bytes(track.bytes)),
            ])
        }
    });
    let table = Table::new(
        rows,
        [
            Constraint::Fill(3),
            Constraint::Fill(2),
            Constraint::Length(composer_width),
            Constraint::Fill(2),
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Length(7),
            Constraint::Length(9),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(" Library "))
    .row_highlight_style(
        Style::default()
            .add_modifier(Modifier::REVERSED)
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("› ");
    frame.render_stateful_widget(table, table_area, &mut app.state);

    let footer_text = if let Some(input) = &app.search_input {
        format!("Search albums/artists: {input}  · Enter apply · Esc cancel · empty Enter clears")
    } else if app.filter_menu.is_some() {
        "Filter menu: ↑/↓ select · Enter apply · Esc cancel".into()
    } else if app.search.is_some() {
        "↑/k ↓/j select · Enter toggle · → expand · ← collapse · Ctrl-K search · Esc clear filter · ? help · q quit".into()
    } else if let Some(status) = &app.status {
        format!("{status} · c queue · C convert · d delete originals · q quit")
    } else {
        "↑/k ↓/j select · Enter toggle · Space play/stop · e edit · i path · m MusicBrainz · a covers · r rename · f filter · c queue · C convert · d delete · v view · Ctrl-K search · ? help · q quit"
            .into()
    };
    frame.render_widget(
        Paragraph::new(footer_text).block(Block::default().borders(Borders::ALL)),
        footer_area,
    );

    if let Some(editor) = &app.editor {
        render_editor(frame, editor);
    }
    if let Some(paths) = &app.path_inspector {
        render_path_inspector(frame, paths);
    }
    if let Some(dialog) = &mut app.artwork_dialog {
        app.artwork_scroll_max = render_artwork(frame, dialog, app.artwork_scroll);
    }
    if let Some(comparison) = &app.musicbrainz_comparison {
        render_musicbrainz_comparison(frame, comparison);
    }
    if let Some(progress) = &app.conversion_progress {
        render_conversion_progress(frame, progress);
    }
    if let Some(preview) = &app.conversion_preview {
        render_conversion_preview(frame, preview);
    }
    if let Some(result) = &app.conversion_result {
        render_conversion_result(frame, result);
    }
    if let Some(preview) = &app.rename_preview {
        render_rename_confirmation(frame, preview);
    }
    if let Some(scroll) = app.delete_confirmation {
        render_delete_confirmation(frame, &app.completed_conversions, scroll);
    }
    if let Some(selected) = app.filter_menu {
        render_filter_menu(frame, selected);
    }
    if let Some(scroll) = app.help {
        render_help(frame, scroll);
    }
}

fn overlay_block(title: &str) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
        .title(title.to_owned())
}

fn render_artwork(frame: &mut Frame, dialog: &mut ArtworkDialog, scroll: usize) -> usize {
    let area = frame.area();
    frame.render_widget(Clear, area);
    let block = overlay_block(" Album artwork ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let rows = Layout::vertical([Constraint::Min(0), Constraint::Length(2)]).split(inner);
    let mut text_area = rows[0];
    let (lines, footer) = match dialog {
        ArtworkDialog::Loading => (
            vec![Line::raw(
                "Looking for local artwork, then online artwork (up to 3 MusicBrainz attempts with backoff)…",
            )],
            "Esc cancel",
        ),
        ArtworkDialog::Writing => (
            vec![Line::raw("Embedding and verifying audio; please wait…")],
            "Writing verified copies",
        ),
        ArtworkDialog::Message(lines) => (
            lines.iter().cloned().map(Line::raw).collect(),
            "↑/↓ scroll · Esc close",
        ),
        ArtworkDialog::Ready(preview) => {
            let columns = Layout::horizontal([Constraint::Percentage(30), Constraint::Fill(1)])
                .spacing(1)
                .split(rows[0]);
            frame.render_stateful_widget(
                StatefulImage::default().resize(Resize::Fit(Some(FilterType::Triangle))),
                columns[0],
                &mut preview.image,
            );
            text_area = columns[1];
            let plan = &preview.plan;
            let mut lines = vec![
                Line::raw(plan.title.clone()),
                Line::raw(plan.cover.source.clone()),
                Line::raw(format!(
                    "{} × {} px · {} KiB per track · {} to embed · {} skipped",
                    preview.dimensions.0,
                    preview.dimensions.1,
                    plan.cover.bytes.len().div_ceil(1024),
                    plan.ready.len(),
                    plan.skipped.len()
                )),
            ];
            if preview.dimensions.0.min(preview.dimensions.1) < 500 {
                lines.push(Line::styled(
                    "Warning: under 500 px on one or both sides. May look soft when enlarged.",
                    Style::default().fg(Color::Yellow),
                ));
            }
            lines.extend([
                Line::raw(
                    "Confirm that this is the correct release/cover. Existing artwork is preserved.",
                ),
                Line::raw(""),
            ]);
            lines.extend(
                plan.ready
                    .iter()
                    .map(|(path, _)| Line::raw(format!("Embed: {}", path.display()))),
            );
            lines.extend(
                plan.skipped
                    .iter()
                    .map(|reason| Line::raw(format!("Skip: {reason}"))),
            );
            let footer = if plan.local_image.is_some() {
                "↑/↓ scroll · y embed; delete source image on success · Esc cancel"
            } else {
                "↑/↓ scroll · y embed in listed tracks · Esc cancel"
            };
            (lines, footer)
        }
    };
    let paragraph = Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false });
    let max_scroll = paragraph
        .line_count(text_area.width)
        .saturating_sub(text_area.height as usize);
    frame.render_widget(
        paragraph.scroll((scroll.min(max_scroll).min(u16::MAX as usize) as u16, 0)),
        text_area,
    );
    frame.render_widget(Paragraph::new(footer), rows[1]);
    max_scroll
}

fn render_musicbrainz_comparison(frame: &mut Frame, comparison: &MusicBrainzComparison) {
    let width = 112.min(frame.area().width.saturating_sub(4));
    let height = 13.min(frame.area().height.saturating_sub(4)).max(7);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let (local, remote_title, remote_lines, summary) = match comparison {
        MusicBrainzComparison::Loading(local) => (
            local,
            " MusicBrainz ",
            vec![Line::styled(
                "Searching MusicBrainz (up to 3 attempts with backoff)…",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )],
            "Searching for the best album match and its release-group genres".into(),
        ),
        MusicBrainzComparison::Ready {
            local,
            remote: Some(remote),
        } => (
            local,
            " MusicBrainz match ",
            remote_metadata_lines(remote),
            format!(
                "Best MusicBrainz match{}",
                remote
                    .score
                    .map(|score| format!(" ({score}% search score)"))
                    .unwrap_or_default()
            ),
        ),
        MusicBrainzComparison::Ready {
            local,
            remote: None,
        } => (
            local,
            " MusicBrainz ",
            vec![Line::styled(
                "No matching release found.",
                Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
            )],
            "No release matched the local album and artist".into(),
        ),
        MusicBrainzComparison::Failed { local, error } => (
            local,
            " MusicBrainz ",
            vec![Line::styled(error, Style::default().fg(DANGER))],
            "Lookup could not be completed".into(),
        ),
    };
    let outer = overlay_block(" MusicBrainz album comparison ");
    let inner = outer.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(outer, popup);
    let [summary_area, comparison_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    frame.render_widget(
        Paragraph::new(Line::styled(
            truncate_to_width(&summary, summary_area.width as usize),
            Style::default().fg(EMPHASIS),
        )),
        summary_area,
    );
    let [local_area, remote_area] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
            .areas(comparison_area);
    frame.render_widget(
        Paragraph::new(local_metadata_lines(local)).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(STRUCTURE))
                .title(" Local file tags "),
        ),
        local_area,
    );
    frame.render_widget(
        Paragraph::new(remote_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(remote_title),
        ),
        remote_area,
    );
    let footer = match comparison {
        MusicBrainzComparison::Ready {
            local,
            remote: Some(remote),
        } if !remote.genres.is_empty() => format!(
            "g apply top genre to selected {} ({} track(s)) · Esc/Enter/m close",
            local.target.label(),
            local.paths.len()
        ),
        _ => "Esc, Enter, or m to close · no MusicBrainz data is written".into(),
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn local_metadata_lines(local: &LocalAlbumMetadata) -> Vec<Line<'static>> {
    metadata_lines(vec![
        ("Album", local.title.clone()),
        ("Artist", local.artist.clone()),
        ("Genre", local.genre.clone().unwrap_or_else(|| "—".into())),
        (
            "Release date",
            local.release_date.clone().unwrap_or_else(|| "—".into()),
        ),
        ("Tracks", local.track_count.to_string()),
    ])
}

fn remote_metadata_lines(remote: &AlbumMatch) -> Vec<Line<'static>> {
    metadata_lines(vec![
        ("Album", remote.title.clone()),
        ("Artist", remote.artist.clone()),
        (
            "Genres",
            if remote.genres.is_empty() {
                "—".into()
            } else {
                remote.genres.join(", ")
            },
        ),
        (
            "Release date",
            remote.release_date.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "Tracks",
            remote
                .track_count
                .map(|count| count.to_string())
                .unwrap_or_else(|| "—".into()),
        ),
        (
            "Country",
            remote.country.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "Format",
            remote.format.clone().unwrap_or_else(|| "—".into()),
        ),
    ])
}

fn genre_summary(tracks: &[Track]) -> Option<String> {
    let genres: BTreeSet<_> = tracks
        .iter()
        .filter_map(|track| track.genre.as_deref())
        .collect();
    if genres.is_empty() {
        return None;
    }
    if genres.len() == 1 && tracks.iter().all(|track| track.genre.is_some()) {
        return genres.first().map(|genre| (*genre).to_owned());
    }
    let mut values: Vec<_> = genres.into_iter().collect();
    if tracks.iter().any(|track| track.genre.is_none()) {
        values.push("—");
    }
    Some(format!("Mixed ({})", values.join(", ")))
}

fn metadata_lines(values: Vec<(&str, String)>) -> Vec<Line<'static>> {
    values
        .into_iter()
        .map(|(label, value)| {
            Line::styled(
                format!("{label:<13}{value}"),
                Style::default().fg(Color::White),
            )
        })
        .collect()
}

fn render_help(frame: &mut Frame, scroll: usize) {
    let width = 80.min(frame.area().width.saturating_sub(4));
    let available_height = frame.area().height.saturating_sub(4);
    let visible_capacity = available_height.saturating_sub(5).max(1) as usize;
    let start = scroll.min(HELP_CONTROLS.len().saturating_sub(visible_capacity));
    let visible_controls = HELP_CONTROLS
        .len()
        .saturating_sub(start)
        .min(visible_capacity);
    let height = (visible_controls as u16 + 5).min(available_height).max(5);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let mut lines = vec![Line::raw(format!(
        "Showing {}–{} of {} controls",
        start + 1,
        start + visible_controls,
        HELP_CONTROLS.len()
    ))];
    lines.extend(
        HELP_CONTROLS
            .iter()
            .skip(start)
            .take(visible_controls)
            .map(|(key, action)| Line::raw(format!("{key:<14} {action}"))),
    );
    lines.push(Line::raw(""));
    lines.push(Line::raw("↑/k ↓/j scroll · ?, Enter, or Esc close"));
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(overlay_block(" Help ")), popup);
}

fn render_filter_menu(frame: &mut Frame, selected: usize) {
    let width = 42.min(frame.area().width.saturating_sub(4));
    let height = (TrackFilter::OPTIONS.len() as u16 + 6).min(frame.area().height.saturating_sub(4));
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let mut lines = vec![Line::raw("Choose a track filter:"), Line::raw("")];
    for (index, filter) in TrackFilter::OPTIONS.iter().enumerate() {
        let label = filter.map(TrackFilter::label).unwrap_or("All tracks");
        let style = if index == selected {
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::styled(
            format!(" {} {label}", if index == selected { ">" } else { " " }),
            style,
        ));
    }
    lines.push(Line::raw(""));
    lines.push(Line::raw(
        "New uses the file modification time from the last 14 days.",
    ));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" Filter ")),
        popup,
    );
}

fn render_rename_confirmation(frame: &mut Frame, preview: &RenamePreview) {
    let width = 110.min(frame.area().width.saturating_sub(4));
    let available_height = frame.area().height.saturating_sub(4);
    let visible_capacity = (available_height.saturating_sub(6) as usize / 2).max(1);
    let start = preview
        .scroll
        .min(preview.plans.len().saturating_sub(visible_capacity));
    let visible_plans = preview
        .plans
        .len()
        .saturating_sub(start)
        .min(visible_capacity);
    let height = (visible_plans as u16 * 2 + 6).min(available_height).max(5);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let mut lines = vec![Line::raw(format!(
        "{} track(s) ready · {} skipped · showing {}–{} of {}",
        preview.ready_count(),
        preview.skipped_count(),
        start + 1,
        start + visible_plans,
        preview.plans.len()
    ))];
    for plan in preview.plans.iter().skip(start).take(visible_plans) {
        match (&plan.status, &plan.target) {
            (RenameStatus::Ready, Some(target)) => {
                lines.push(Line::raw(format!(
                    "RENAME  {}",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(format!(
                    "    →   {}",
                    compact_preview_path(target)
                )));
            }
            (RenameStatus::Unchanged, _) => {
                lines.push(Line::raw(format!(
                    "KEEP    {} (already matches)",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(""));
            }
            (RenameStatus::MissingTrackNumber, _) => {
                lines.push(Line::raw(format!(
                    "SKIP    {} (missing track number)",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(""));
            }
            (RenameStatus::MissingDiscNumber, _) => {
                lines.push(Line::raw(format!(
                    "SKIP    {} (multi-disc album, but disc number is missing)",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(""));
            }
            (RenameStatus::Conflict, Some(target)) => {
                lines.push(Line::raw(format!(
                    "SKIP    {}",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(format!(
                    "    →   {} (target already exists or is duplicated)",
                    compact_preview_path(target)
                )));
            }
            _ => unreachable!("rename plans with a target status include a target path"),
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::raw(
        "↑/k ↓/j review · y confirm rename · Esc keep current names",
    ));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" Review rename ")),
        popup,
    );
}

fn render_delete_confirmation(
    frame: &mut Frame,
    conversions: &[CompletedConversion],
    scroll: usize,
) {
    let width = 110.min(frame.area().width.saturating_sub(4));
    let available_height = frame.area().height.saturating_sub(4);
    let visible_capacity = (available_height.saturating_sub(7) as usize / 2).max(1);
    let start = scroll.min(conversions.len().saturating_sub(visible_capacity));
    let visible_conversions = conversions
        .len()
        .saturating_sub(start)
        .min(visible_capacity);
    let height = (visible_conversions as u16 * 2 + 7)
        .min(available_height)
        .max(5);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let mut lines = vec![Line::raw(format!(
        "Delete {} verified original track(s)? This cannot be undone. Showing {}–{} of {}.",
        conversions.len(),
        start + 1,
        start + visible_conversions,
        conversions.len()
    ))];
    for completed in conversions.iter().skip(start).take(visible_conversions) {
        lines.push(Line::raw(format!(
            "DELETE  {}",
            completed.original.display()
        )));
        lines.push(Line::raw(format!("KEEP    {}", completed.output.display())));
    }
    lines.push(Line::raw(""));
    lines.push(Line::raw(
        "↑/k ↓/j review · M4As are re-verified.  y confirm deletion · Esc keep originals",
    ));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" Review original-file deletion ")),
        popup,
    );
}

fn render_editor(frame: &mut Frame, editor: &MetadataEditor) {
    let width = 70.min(frame.area().width.saturating_sub(4));
    let date_is_valid = library::is_valid_release_date(editor.release_date());
    let mut lines = vec![
        Line::raw("←/→ move cursor · Tab/↑/↓ switch field · Enter save · Esc cancel"),
        Line::raw("Ctrl+C copy field · Paste with your terminal shortcut"),
        Line::raw(""),
    ];
    for (index, (label, value)) in editor.labels().iter().zip(&editor.values).enumerate() {
        let marker = if index == editor.active_field {
            ">"
        } else {
            " "
        };
        let style = if *label == "Release date" && !date_is_valid {
            Style::default().fg(DANGER).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::styled(format!("{marker} {label}: {value}"), style));
    }
    if let Some(error) = &editor.validation_error {
        lines.push(Line::raw(""));
        lines.push(Line::styled(error, Style::default().fg(DANGER)));
    } else if !date_is_valid {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "Invalid date — use YYYY, YYYY-MM, or YYYY-MM-DD. Enter is disabled.",
            Style::default().fg(DANGER),
        ));
    }
    let height = (lines.len() as u16 + 2)
        .min(frame.area().height.saturating_sub(4))
        .max(5);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" Edit metadata ")),
        popup,
    );
    let active_label = editor.labels()[editor.active_field];
    let active_value = &editor.values[editor.active_field];
    let cursor_prefix = format!("> {active_label}: {}", &active_value[..editor.cursor()]);
    let cursor_column = Line::raw(cursor_prefix).width() as u16;
    let cursor_x = popup.x + 1 + cursor_column;
    let cursor_y = popup.y + 4 + editor.active_field as u16;
    if cursor_x < popup.x + popup.width - 1 && cursor_y < popup.y + popup.height - 1 {
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn renamed_track_path(track: &Track, multi_disc: bool) -> Result<PathBuf, RenamePathError> {
    let number = track
        .track_number
        .ok_or(RenamePathError::MissingTrackNumber)?;
    let disc = multi_disc
        .then(|| track.disc_number.ok_or(RenamePathError::MissingDiscNumber))
        .transpose()?;
    let title = sanitized_file_stem(&track.title);
    let extension = track
        .path
        .extension()
        .and_then(|extension| extension.to_str());
    let stem = match disc {
        Some(disc) => format!("disc_{disc}_{number:02}_{title}"),
        None => format!("{number:02}_{title}"),
    };
    let filename = match extension {
        Some(extension) if !extension.is_empty() => format!("{stem}.{extension}"),
        _ => stem,
    };
    Ok(track.path.with_file_name(filename))
}

fn build_rename_preview(tracks: Vec<Track>, multi_disc: bool) -> RenamePreview {
    let proposed_targets: BTreeMap<_, _> = tracks
        .iter()
        .filter_map(|track| {
            renamed_track_path(track, multi_disc)
                .ok()
                .filter(|target| target != &track.path)
        })
        .fold(BTreeMap::new(), |mut targets, target| {
            *targets.entry(target).or_insert(0usize) += 1;
            targets
        });
    let plans = tracks
        .into_iter()
        .map(|track| match renamed_track_path(&track, multi_disc) {
            Err(error) => RenamePlan {
                source: track.path,
                target: None,
                status: match error {
                    RenamePathError::MissingTrackNumber => RenameStatus::MissingTrackNumber,
                    RenamePathError::MissingDiscNumber => RenameStatus::MissingDiscNumber,
                },
            },
            Ok(target) if target == track.path => RenamePlan {
                source: track.path,
                target: Some(target),
                status: RenameStatus::Unchanged,
            },
            Ok(target)
                if target.exists()
                    || proposed_targets
                        .get(&target)
                        .is_some_and(|count| *count > 1) =>
            {
                RenamePlan {
                    source: track.path,
                    target: Some(target),
                    status: RenameStatus::Conflict,
                }
            }
            Ok(target) => RenamePlan {
                source: track.path,
                target: Some(target),
                status: RenameStatus::Ready,
            },
        })
        .collect();
    RenamePreview { plans, scroll: 0 }
}

fn build_conversion_preview(root: &Path, queued: &[PathBuf]) -> ConversionPreview {
    let plans = queued
        .iter()
        .map(|source| {
            if source
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("m4a"))
            {
                return ConversionPlan {
                    source: source.clone(),
                    output: Some(source.clone()),
                    status: ConversionPlanStatus::AlreadyM4a,
                };
            }
            match conversion::output_path(root, source) {
                Err(_) => ConversionPlan {
                    source: source.clone(),
                    output: None,
                    status: ConversionPlanStatus::OutsideLibrary,
                },
                Ok(output) if output.exists() => ConversionPlan {
                    source: source.clone(),
                    output: Some(output),
                    status: ConversionPlanStatus::OutputExists,
                },
                Ok(output) => ConversionPlan {
                    source: source.clone(),
                    output: Some(output),
                    status: ConversionPlanStatus::Ready,
                },
            }
        })
        .collect();
    ConversionPreview { plans, scroll: 0 }
}

fn compact_preview_path(path: &Path) -> String {
    let components: Vec<_> = path.components().collect();
    if components.len() <= 5 {
        return path.display().to_string();
    }

    let mut prefix = PathBuf::new();
    for component in components.iter().take(3) {
        prefix.push(component.as_os_str());
    }
    prefix.push("…");
    prefix.push(components[components.len() - 2].as_os_str());
    prefix.push(
        components
            .last()
            .expect("a non-empty path has a final component")
            .as_os_str(),
    );
    prefix.display().to_string()
}

fn sanitized_file_stem(title: &str) -> String {
    let mut filename = String::new();
    for character in title.trim().trim_matches('.').chars() {
        if character == '?' {
            continue;
        }
        let separator = matches!(
            character,
            '/' | '\\' | ':' | '*' | '"' | '<' | '>' | '|' | '\0'
        ) || character.is_whitespace();
        if separator {
            if !filename.ends_with('_') {
                filename.push('_');
            }
        } else {
            filename.push(character);
        }
    }
    if filename.is_empty() {
        "Untitled".into()
    } else {
        filename
    }
}

fn render_path_inspector(frame: &mut Frame, inspector: &PathInspector) {
    let width = 100.min(frame.area().width.saturating_sub(4));
    let available_height = frame.area().height.saturating_sub(4);
    let visible_capacity = available_height.saturating_sub(5).max(1) as usize;
    let start = inspector
        .selected
        .saturating_sub(visible_capacity.saturating_sub(1))
        .min(inspector.paths.len().saturating_sub(visible_capacity));
    let visible_paths = inspector
        .paths
        .len()
        .saturating_sub(start)
        .min(visible_capacity);
    let height = (visible_paths as u16 + 5).min(available_height).max(5);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let path_width = width.saturating_sub(5);
    let mut lines = vec![Line::raw(format!(
        "Showing {}–{} of {} paths",
        start + 1,
        start + visible_paths,
        inspector.paths.len()
    ))];
    lines.extend(
        inspector
            .paths
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_paths)
            .map(|(index, path)| {
                let marker = if index == inspector.selected {
                    "› "
                } else {
                    "  "
                };
                let offset = if index == inspector.selected {
                    inspector.horizontal_offset
                } else {
                    0
                };
                Line::raw(format!(
                    "{marker}{}",
                    horizontal_path_view(&path.display().to_string(), offset, path_width)
                ))
            }),
    );
    lines.push(Line::raw(""));
    lines.push(Line::raw(
        "↑/k ↓/j select · ←/h →/l scroll path · Esc, Enter, or i close",
    ));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" File paths ")),
        popup,
    );
}

fn horizontal_path_view(path: &str, offset: usize, max_width: u16) -> String {
    let characters: Vec<_> = path.chars().collect();
    let start = offset.min(characters.len());
    let mut result = if start > 0 {
        "…".to_string()
    } else {
        String::new()
    };
    let mut used = Line::raw(&result).width();
    for (index, character) in characters.iter().enumerate().skip(start) {
        let character_width = Line::raw(character.to_string()).width();
        let has_more = index + 1 < characters.len();
        let suffix_width = usize::from(has_more);
        if used + character_width + suffix_width > max_width as usize {
            break;
        }
        result.push(*character);
        used += character_width;
    }
    let shown_characters = result
        .chars()
        .count()
        .saturating_sub(usize::from(start > 0));
    if start + shown_characters < characters.len()
        && Line::raw(&result).width() < max_width as usize
    {
        result.push('…');
    }
    result
}

fn render_conversion_progress(frame: &mut Frame, progress: &ConversionProgress) {
    let width = 48.min(frame.area().width.saturating_sub(4));
    let height = 9.min(frame.area().height.saturating_sub(4));
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let remaining = progress.total.saturating_sub(progress.processed);
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spinner =
        SPINNER[(progress.started_at.elapsed().as_millis() / 80 % SPINNER.len() as u128) as usize];
    let current = progress
        .current_path
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("Preparing next track…");
    let lines = vec![
        Line::styled(
            format!("{spinner} Converting: {current}"),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::raw(format!(
            "Processed: {}/{}",
            progress.processed, progress.total
        )),
        Line::styled(
            format!("Successful: {}", progress.successful),
            Style::default().fg(SUCCESS),
        ),
        Line::styled(
            format!("Unsuccessful: {}", progress.unsuccessful),
            Style::default().fg(DANGER),
        ),
        Line::raw(format!("Remaining: {remaining}")),
    ];
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" Conversion progress ")),
        popup,
    );
}

fn render_conversion_preview(frame: &mut Frame, preview: &ConversionPreview) {
    let width = 110.min(frame.area().width.saturating_sub(4));
    let available_height = frame.area().height.saturating_sub(4);
    let visible_capacity = (available_height.saturating_sub(6) as usize / 2).max(1);
    let start = preview
        .scroll
        .min(preview.plans.len().saturating_sub(visible_capacity));
    let visible_plans = preview
        .plans
        .len()
        .saturating_sub(start)
        .min(visible_capacity);
    let height = (visible_plans as u16 * 2 + 6).min(available_height).max(5);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let mut lines = vec![Line::raw(format!(
        "M4A files are written beside their sources · {} ready · {} skipped · showing {}–{} of {}",
        preview.ready_count(),
        preview.skipped_count(),
        start + 1,
        start + visible_plans,
        preview.plans.len()
    ))];
    for plan in preview.plans.iter().skip(start).take(visible_plans) {
        match (&plan.status, &plan.output) {
            (ConversionPlanStatus::Ready, Some(output)) => {
                lines.push(Line::raw(format!(
                    "CONVERT  {}",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(format!(
                    "    →    {}",
                    compact_preview_path(output)
                )));
            }
            (ConversionPlanStatus::AlreadyM4a, _) => {
                lines.push(Line::raw(format!(
                    "SKIP     {} (already M4A)",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(""));
            }
            (ConversionPlanStatus::OutputExists, Some(output)) => {
                lines.push(Line::raw(format!(
                    "SKIP     {}",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(format!(
                    "    →    {} (output already exists)",
                    compact_preview_path(output)
                )));
            }
            (ConversionPlanStatus::OutsideLibrary, _) => {
                lines.push(Line::raw(format!(
                    "SKIP     {} (outside the selected library)",
                    compact_preview_path(&plan.source)
                )));
                lines.push(Line::raw(""));
            }
            _ => unreachable!("conversion plans have an output whenever their status needs one"),
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::raw(
        "↑/k ↓/j review · y start ready conversions · Esc keep queue",
    ));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" Review M4A conversion ")),
        popup,
    );
}

fn render_conversion_result(frame: &mut Frame, result: &ConversionResult) {
    let width = 110.min(frame.area().width.saturating_sub(4));
    let available_height = frame.area().height.saturating_sub(4);
    let visible_capacity = (available_height.saturating_sub(6) as usize / 2).max(1);
    let start = result
        .scroll
        .min(result.total().saturating_sub(visible_capacity));
    let visible_entries = result.total().saturating_sub(start).min(visible_capacity);
    let height = (visible_entries as u16 * 2 + 6)
        .min(available_height)
        .max(5);
    let popup = ratatui::layout::Rect {
        x: frame.area().x + (frame.area().width.saturating_sub(width)) / 2,
        y: frame.area().y + (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let mut lines = vec![Line::raw(format!(
        "{} verified · {} failed · {} remain queued · showing {}–{} of {}",
        result.successful.len(),
        result.failures.len(),
        result.remaining_queued,
        start + 1,
        start + visible_entries,
        result.total()
    ))];
    for entry in start..start + visible_entries {
        if let Some(completed) = result.successful.get(entry) {
            lines.push(Line::raw(format!(
                "VERIFIED  {}",
                compact_preview_path(&completed.original)
            )));
            lines.push(Line::raw(format!(
                "    →     {}",
                compact_preview_path(&completed.output)
            )));
        } else {
            let failure = &result.failures[entry - result.successful.len()];
            lines.push(Line::raw(format!(
                "FAILED    {}",
                compact_preview_path(&failure.source)
            )));
            lines.push(Line::raw(format!("    {}", failure.error)));
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::raw("↑/k ↓/j review · Esc close"));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(overlay_block(" Conversion results ")),
        popup,
    );
}

fn start_playback(path: &Path) -> io::Result<Child> {
    Command::new("ffplay")
        .args(["-nodisp", "-autoexit", "-loglevel", "error"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn playback_queue(tracks: &[Track], start: usize) -> Vec<PlaybackTrack> {
    tracks[start..]
        .iter()
        .chain(&tracks[..start])
        .map(|track| PlaybackTrack {
            path: track.path.clone(),
            title: track.title.clone(),
        })
        .collect()
}

fn animated_wave(elapsed: Duration) -> &'static str {
    const FRAMES: [&str; 4] = ["▁▃▅", "▃▅▃", "▅▃▁", "▃▁▃"];
    FRAMES[(elapsed.as_millis() / 160 % FRAMES.len() as u128) as usize]
}

fn marquee(text: &str, width: usize, elapsed: Duration) -> String {
    let characters: Vec<_> = text.chars().collect();
    let offset = (elapsed.as_millis() / 180 % (characters.len() + width) as u128) as isize
        - characters.len() as isize;
    (0..width)
        .map(|column| {
            let index = column as isize - offset;
            characters.get(index as usize).copied().unwrap_or(' ')
        })
        .collect()
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop_playback();
    }
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn format_release_year(date: &str) -> &str {
    date.get(..4)
        .filter(|year| year.chars().all(|character| character.is_ascii_digit()))
        .unwrap_or(date)
}

fn album_duration(tracks: &[Track]) -> Option<Duration> {
    tracks
        .iter()
        .filter_map(|track| track.duration)
        .reduce(|total, duration| total + duration)
}

fn album_duration_from_refs(tracks: &[&Track]) -> Option<Duration> {
    tracks
        .iter()
        .filter_map(|track| track.duration)
        .reduce(|total, duration| total + duration)
}

fn album_format_summary(tracks: &[Track]) -> String {
    let formats: BTreeSet<_> = tracks
        .iter()
        .filter_map(|track| track.path.extension()?.to_str())
        .map(str::to_ascii_uppercase)
        .collect();
    match formats.len() {
        0 => "—".into(),
        1 => formats.into_iter().next().expect("one format is present"),
        _ => "MIXED".into(),
    }
}

fn album_format_summary_from_refs(tracks: &[&Track]) -> String {
    let formats: BTreeSet<_> = tracks
        .iter()
        .filter_map(|track| track.path.extension()?.to_str())
        .map(str::to_ascii_uppercase)
        .collect();
    match formats.len() {
        0 => "—".into(),
        1 => formats.into_iter().next().expect("one format is present"),
        _ => "MIXED".into(),
    }
}

// Keep an empty composer column to a single cell, including its header.
fn composer_column_width<'a>(composers: impl Iterator<Item = &'a str>) -> u16 {
    composers
        .map(|composer| Line::raw(composer).width())
        .max()
        .map_or(1, |width| width.clamp(8, 28) as u16)
}

fn format_bytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn track(
        title: &str,
        artist: &str,
        album_artist: &str,
        album: &str,
        track_number: u32,
    ) -> Track {
        Track {
            path: PathBuf::from(format!("{track_number}.mp3")),
            title: title.into(),
            artist: artist.into(),
            composer: None,
            album_artist: album_artist.into(),
            album: album.into(),
            genre: Some("Hip-Hop".into()),
            release_date: Some("2005".into()),
            has_embedded_artwork: true,
            track_number: Some(track_number),
            disc_number: None,
            disc_total: None,
            disc_subtitle: None,
            duration: Some(Duration::from_secs(180)),
            bytes: 1,
        }
    }

    #[test]
    fn artwork_preview_renders_at_small_sizes_and_cancel_never_starts_a_writer() {
        use ratatui::{Terminal, backend::TestBackend};
        let plan = artwork::Plan {
            title: "Test artist — Test album".into(),
            cover: artwork::Cover {
                bytes: {
                    let mut jpeg = Vec::new();
                    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
                        .encode_image(&image::DynamicImage::new_rgb8(80, 80))
                        .unwrap();
                    jpeg
                },
                source: "Embedded: /example/two.m4a".into(),
            },
            ready: vec![(PathBuf::from("/example/one.m4a"), [0; 32])],
            skipped: vec!["/example/two.m4a: existing artwork preserved".into()],
            local_image: None,
        };
        let mut app = App::from_tracks(PathBuf::from("/example"), vec![], 0);
        let preview = ArtworkPreview::new(plan, &Picker::halfblocks()).unwrap();
        app.artwork_dialog = Some(ArtworkDialog::Ready(Box::new(preview)));
        for (width, height) in [(100, 24), (30, 10), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    render_artwork(frame, app.artwork_dialog.as_mut().unwrap(), 0);
                })
                .unwrap();
            if width == 100 {
                let content = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(content.contains("y embed"));
                assert!(content.contains("Warning: under 500 px"));
                assert!(content.contains("Embedded:"));
                assert!(content.contains("one.m4a"));
            }
        }
        app.handle_artwork(KeyCode::Esc);
        assert!(app.artwork_dialog.is_none());
        assert!(app.artwork_write_receiver.is_none());
    }

    #[test]
    fn composer_column_expands_and_shrinks_with_displayed_metadata() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut composed = track(
            "Moonlight Sonata",
            "Solomon",
            "Various Artists",
            "Classical",
            1,
        );
        composed.composer = Some("Ludwig van Beethoven".into());
        let missing = track("Other piece", "Solomon", "Various Artists", "Classical", 2);
        let mut app = App::from_tracks(PathBuf::new(), vec![composed, missing], 0);
        app.expanded_albums.insert(0);
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let lines: Vec<String> = terminal
            .backend()
            .buffer()
            .content
            .chunks(160)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let header = lines.iter().find(|line| line.contains("Composer")).unwrap();
        let column = header.find("Composer").unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Ludwig van Beethoven"))
        );
        let missing_row = lines
            .iter()
            .find(|line| line.contains("Other piece"))
            .unwrap();
        // Buffer coordinates are character cells, not UTF-8 byte offsets.
        let column = header[..column].chars().count();
        assert_eq!(missing_row.chars().nth(column), Some('-'));

        app.albums[0].tracks[0].composer = None;
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let lines: Vec<String> = terminal
            .backend()
            .buffer()
            .content
            .chunks(160)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let header = lines.iter().find(|line| line.contains("Formats")).unwrap();
        assert!(!header.contains("Composer"));
        assert!(header.contains("- Tracks"));
    }

    #[test]
    fn groups_an_album_and_sorts_its_tracks_by_number() {
        let albums = group_by_album(vec![
            track("Second", "Artist", "Artist", "Album", 2),
            track("First", "Artist", "Artist", "Album", 1),
        ]);
        assert_eq!(albums.len(), 1);
        assert_eq!(
            albums[0]
                .tracks
                .iter()
                .map(|track| track.title.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second"]
        );
    }

    #[test]
    fn sorts_a_multi_disc_album_by_disc_then_track_number() {
        let mut disc_two_first = track("Disc two first", "Artist", "Artist", "Album", 1);
        disc_two_first.disc_number = Some(2);
        disc_two_first.disc_total = Some(2);
        let mut disc_one_second = track("Disc one second", "Artist", "Artist", "Album", 2);
        disc_one_second.disc_number = Some(1);
        disc_one_second.disc_total = Some(2);
        let mut disc_one_first = track("Disc one first", "Artist", "Artist", "Album", 1);
        disc_one_first.disc_number = Some(1);
        disc_one_first.disc_total = Some(2);

        let albums = group_by_album(vec![disc_two_first, disc_one_second, disc_one_first]);

        assert_eq!(
            albums[0]
                .tracks
                .iter()
                .map(|track| track.title.as_str())
                .collect::<Vec<_>>(),
            ["Disc one first", "Disc one second", "Disc two first"]
        );
    }

    #[test]
    fn expanded_multi_disc_albums_show_disc_rows_before_their_tracks() {
        let mut disc_one = track("Disc one", "Artist", "Artist", "Album", 1);
        disc_one.disc_number = Some(1);
        disc_one.disc_total = Some(2);
        disc_one.disc_subtitle = Some("Studio".into());
        let mut disc_two = track("Disc two", "Artist", "Artist", "Album", 1);
        disc_two.disc_number = Some(2);
        disc_two.disc_total = Some(2);
        disc_two.disc_subtitle = Some("Live".into());
        let mut app = App::from_tracks(PathBuf::new(), vec![disc_two, disc_one], 0);
        app.expanded_albums.insert(0);

        assert_eq!(
            app.visible_rows(),
            vec![
                LibraryRow::Album(0),
                LibraryRow::Disc {
                    album: 0,
                    disc: Some(1)
                },
                LibraryRow::Disc {
                    album: 0,
                    disc: Some(2)
                },
            ]
        );

        app.expanded_discs.insert((0, Some(2)));
        assert_eq!(
            app.visible_rows(),
            vec![
                LibraryRow::Album(0),
                LibraryRow::Disc {
                    album: 0,
                    disc: Some(1)
                },
                LibraryRow::Disc {
                    album: 0,
                    disc: Some(2)
                },
                LibraryRow::Track { album: 0, track: 1 },
            ]
        );
    }

    #[test]
    fn groups_compilation_tracks_with_different_album_artists() {
        let albums = group_by_album(vec![
            track("First", "Artist One", "Artist One", "Smash Hits Vol. 20", 1),
            track(
                "Second",
                "Artist Two",
                "Artist Two",
                "Smash Hits Vol. 20",
                2,
            ),
        ]);

        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].artist, "Various Artists");
        assert_eq!(albums[0].tracks.len(), 2);
    }

    #[test]
    fn search_matches_featured_track_artists() {
        let app = App::from_tracks(
            PathBuf::new(),
            vec![track(
                "Patiently Waiting",
                "50 Cent feat. Eminem",
                "50 Cent",
                "The Massacre",
                1,
            )],
            0,
        );
        let mut app = app;
        app.search = Some("eminem".into());
        assert_eq!(
            app.visible_rows(),
            vec![
                LibraryRow::Album(0),
                LibraryRow::Track { album: 0, track: 0 }
            ]
        );

        app.clear_search();
        assert_eq!(app.visible_rows(), vec![LibraryRow::Album(0)]);
    }

    #[test]
    fn collapsing_from_a_track_selects_its_album_row() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![track("First", "Artist", "Artist", "Album", 1)],
            0,
        );
        app.expanded_albums.insert(0);
        app.state.select(Some(1));
        app.collapse_selected_album();
        assert!(app.expanded_albums.is_empty());
        assert_eq!(app.state.selected(), Some(0));
    }

    #[test]
    fn marquee_has_a_fixed_width_and_moves_the_title() {
        assert_eq!(
            marquee("A long title", 8, Duration::ZERO).chars().count(),
            8
        );
        assert_ne!(
            marquee("A long title", 8, Duration::ZERO),
            marquee("A long title", 8, Duration::from_millis(2_000))
        );
    }

    #[test]
    fn folder_view_derives_group_artist_and_album_from_paths() {
        let mut first = track(
            "First",
            "Metadata artist",
            "Metadata artist",
            "Metadata album",
            1,
        );
        first.path = PathBuf::from("/music/Rap/50 Cent/The Massacre/01.mp3");
        let folders = group_by_folder(Path::new("/music"), vec![first]);
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].group.as_deref(), Some("Rap"));
        assert_eq!(folders[0].artist, "50 Cent");
        assert_eq!(folders[0].title, "The Massacre");
    }

    #[test]
    fn folder_view_creates_separate_top_level_groups() {
        let mut mine = track("First", "Artist", "Artist", "Album", 1);
        mine.path = PathBuf::from("/music/me/Artist/Album/01.mp3");
        let mut lucas = track("Second", "Artist", "Artist", "Album", 1);
        lucas.path = PathBuf::from("/music/lucas/Artist/Album/01.mp3");
        let albums = group_by_folder(Path::new("/music"), vec![mine, lucas]);
        let groups = folder_groups(&albums);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].title, "lucas");
        assert_eq!(groups[1].title, "me");
    }

    #[test]
    fn no_release_date_filter_keeps_only_matching_tracks() {
        let mut missing_date = track("Missing date", "Artist", "Artist", "Album", 1);
        missing_date.release_date = None;
        let app = App::from_tracks(
            PathBuf::new(),
            vec![
                missing_date,
                track("Has date", "Artist", "Artist", "Album", 2),
            ],
            0,
        );
        let mut app = app;
        app.active_filter = Some(TrackFilter::NoReleaseDate);
        app.expanded_albums.insert(0);
        assert_eq!(
            app.visible_rows(),
            vec![
                LibraryRow::Album(0),
                LibraryRow::Track { album: 0, track: 0 }
            ]
        );
    }

    #[test]
    fn missing_cover_filter_hides_complete_albums_and_covered_tracks() {
        let mut missing = track("Missing", "Artist", "Artist", "Album", 1);
        missing.has_embedded_artwork = false;
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![
                missing,
                track("Covered", "Artist", "Artist", "Album", 2),
                track("Complete", "Artist", "Artist", "Other album", 1),
            ],
            0,
        );
        app.active_filter = Some(TrackFilter::NoArtwork);
        app.expanded_albums.insert(0);
        assert_eq!(
            app.visible_rows(),
            vec![
                LibraryRow::Album(0),
                LibraryRow::Track { album: 0, track: 0 },
            ]
        );
        app.albums[0].tracks[0].has_embedded_artwork = true;
        assert!(app.visible_rows().is_empty());
    }

    #[test]
    fn no_genre_filter_keeps_only_tracks_without_a_genre() {
        let mut missing_genre = track("Missing genre", "Artist", "Artist", "Album", 1);
        missing_genre.genre = None;
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![
                missing_genre,
                track("Has genre", "Artist", "Artist", "Album", 2),
            ],
            0,
        );
        app.active_filter = Some(TrackFilter::NoGenre);
        app.expanded_albums.insert(0);

        assert_eq!(
            app.visible_rows(),
            vec![
                LibraryRow::Album(0),
                LibraryRow::Track { album: 0, track: 0 }
            ]
        );
    }

    #[test]
    fn visible_library_totals_reflect_active_search_and_track_filter() {
        let mut first = track("First", "Artist One", "Artist One", "Record One", 1);
        first.release_date = None;
        let app = App::from_tracks(
            PathBuf::new(),
            vec![
                first,
                track("Second", "Artist One", "Artist One", "Record One", 2),
                track("Third", "Artist Two", "Artist Two", "Record Two", 1),
            ],
            0,
        );
        let mut app = app;
        app.search = Some("record one".into());

        assert_eq!(app.visible_library_totals(), (1, 2, 2));

        app.active_filter = Some(TrackFilter::NoReleaseDate);
        assert_eq!(app.visible_library_totals(), (1, 1, 1));
    }

    #[test]
    fn metadata_editor_separates_album_artist_from_track_artist() {
        let album_editor = MetadataEditor {
            target: EditorTarget::Album {
                album: 0,
                edit_disc: true,
            },
            values: Vec::new(),
            active_field: 0,
            cursor_positions: Vec::new(),
            validation_error: None,
        };
        let track_editor = MetadataEditor {
            target: EditorTarget::Track { album: 0, track: 0 },
            values: Vec::new(),
            active_field: 0,
            cursor_positions: Vec::new(),
            validation_error: None,
        };
        assert_eq!(
            album_editor.labels(),
            [
                "Album artist",
                "Album",
                "Genre",
                "Disc number",
                "Disc total",
                "Disc subtitle",
                "Release date"
            ]
        );
        assert_eq!(
            track_editor.labels(),
            [
                "Title",
                "Artist",
                "Album",
                "Genre",
                "Track number",
                "Disc number",
                "Disc total",
                "Disc subtitle",
                "Release date"
            ]
        );
    }

    #[test]
    fn album_and_disc_editors_protect_multi_disc_metadata() {
        let mut disc_one = track("Disc one", "Artist", "Artist", "Album", 1);
        disc_one.disc_number = Some(1);
        disc_one.disc_total = Some(2);
        let mut disc_two = track("Disc two", "Artist", "Artist", "Album", 1);
        disc_two.disc_number = Some(2);
        disc_two.disc_total = Some(2);
        let mut app = App::from_tracks(PathBuf::new(), vec![disc_one, disc_two], 0);

        app.open_editor();
        let album_editor = app.editor.take().unwrap();
        assert!(!album_editor.labels().contains(&"Disc number"));

        app.expanded_albums.insert(0);
        app.state.select(Some(1));
        app.open_editor();
        let disc_editor = app.editor.as_ref().unwrap();
        assert_eq!(disc_editor.value("Disc number"), Some("1"));
        assert_eq!(disc_editor.value("Disc total"), Some("2"));
    }

    #[test]
    fn untagged_single_album_editor_can_assign_disc_metadata_in_bulk() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![track("Song", "Artist", "Artist", "Ripped disc", 1)],
            0,
        );

        app.open_editor();

        let editor = app.editor.as_ref().unwrap();
        assert!(editor.labels().contains(&"Genre"));
        assert!(editor.labels().contains(&"Disc number"));
        assert_eq!(editor.value("Disc number"), Some(""));
    }

    #[test]
    fn disc_editor_validation_rejects_impossible_numbers() {
        let editor = metadata_editor(
            EditorTarget::Disc {
                album: 0,
                disc: Some(2),
            },
            vec![
                "Album".into(),
                "Genre".into(),
                "3".into(),
                "2".into(),
                "Bonus".into(),
                "2005".into(),
            ],
        );

        assert_eq!(
            parse_disc_editor_fields(&editor),
            Err(MetadataValidationError {
                field: "Disc total",
                message: "disc total cannot be smaller than disc number.".into()
            })
        );
    }

    #[test]
    fn track_editor_shows_the_metadata_track_number() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![track("Song", "Artist", "Artist", "Album", 18)],
            0,
        );
        app.expanded_albums.insert(0);
        app.state.select(Some(1));

        app.open_editor();

        let editor = app.editor.as_ref().unwrap();
        assert_eq!(editor.value("Track number"), Some("18"));
    }

    #[test]
    fn track_number_validation_rejects_zero_before_writing() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![track("Song", "Artist", "Artist", "Album", 18)],
            0,
        );
        app.expanded_albums.insert(0);
        app.state.select(Some(1));
        app.open_editor();
        let editor = app.editor.as_mut().unwrap();
        let track_number = editor.field_index("Track number").unwrap();
        editor.values[track_number] = "0".into();

        app.save_editor();

        let editor = app.editor.as_ref().unwrap();
        assert_eq!(editor.active_field, track_number);
        assert_eq!(
            editor.validation_error.as_deref(),
            Some("Could not save: track number must be a positive whole number or empty.")
        );
    }

    #[test]
    fn metadata_editor_edits_at_a_unicode_aware_cursor() {
        let mut editor = MetadataEditor {
            target: EditorTarget::Album {
                album: 0,
                edit_disc: false,
            },
            values: vec!["Beyoncé".into()],
            active_field: 0,
            cursor_positions: vec!["Beyoncé".len()],
            validation_error: None,
        };

        editor.move_cursor_left();
        editor.move_cursor_left();
        editor.insert("!");
        editor.backspace();
        editor.delete();

        assert_eq!(editor.values[0], "Beyoné");
        assert_eq!(editor.cursor(), "Beyon".len());
    }

    #[test]
    fn metadata_paste_inserts_single_line_unicode_into_the_focused_field() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![track("Song", "Artist", "Artist", "Beyoncé", 1)],
            0,
        );
        app.open_editor();
        app.handle_editor_key(KeyCode::Tab.into());
        app.handle_editor_key(KeyCode::Left.into());
        app.handle_editor_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));

        app.handle_paste("\r\nø\r\n\x07Ø\tå\n".into());
        app.handle_editor_key(KeyCode::Backspace.into());
        app.handle_editor_key(KeyCode::Char('!').into());

        let editor = app.editor.as_ref().unwrap();
        assert_eq!(editor.value("Album"), Some("Beyoncø Ø !é"));
        assert_eq!(editor.value("Album artist"), Some("Artist"));
        assert_eq!(editor.value("Genre"), Some("Hip-Hop"));
    }

    #[test]
    fn renamed_track_path_uses_number_title_and_original_extension() {
        let mut track = track("A / B? C", "Artist", "Artist", "Album", 3);
        track.path = PathBuf::from("/music/old-name.FLAC");

        assert_eq!(
            renamed_track_path(&track, false).unwrap(),
            PathBuf::from("/music/03_A_B_C.FLAC")
        );
    }

    #[test]
    fn renamed_track_path_strips_question_marks_instead_of_leaving_a_separator() {
        let mut track = track("do_you_wanna_know?", "Artist", "Artist", "Album", 3);
        track.path = PathBuf::from("/music/old-name.m4A");

        assert_eq!(
            renamed_track_path(&track, false).unwrap(),
            PathBuf::from("/music/03_do_you_wanna_know.m4A")
        );
    }

    #[test]
    fn renamed_track_path_prefixes_the_disc_for_multi_disc_albums() {
        let mut track = track("Title", "Artist", "Artist", "Album", 3);
        track.path = PathBuf::from("/music/old-name.m4a");
        track.disc_number = Some(2);
        track.disc_total = Some(2);

        assert_eq!(
            renamed_track_path(&track, true).unwrap(),
            PathBuf::from("/music/disc_2_03_Title.m4a")
        );
    }

    #[test]
    fn detects_multi_disc_albums_from_numbers_or_the_declared_total() {
        let mut disc_one = track("First", "Artist", "Artist", "Album", 1);
        disc_one.disc_number = Some(1);
        let mut disc_two = track("Second", "Artist", "Artist", "Album", 1);
        disc_two.disc_number = Some(2);
        assert!(album_has_multiple_discs(&Album {
            group: None,
            artist: "Artist".into(),
            title: "Album".into(),
            tracks: vec![disc_one.clone(), disc_two],
        }));

        disc_one.disc_total = Some(2);
        assert!(album_has_multiple_discs(&Album {
            group: None,
            artist: "Artist".into(),
            title: "Album".into(),
            tracks: vec![disc_one],
        }));
        assert!(!album_has_multiple_discs(&Album {
            group: None,
            artist: "Artist".into(),
            title: "Album".into(),
            tracks: vec![track("Only", "Artist", "Artist", "Album", 1)],
        }));
    }

    #[test]
    fn renamed_track_path_requires_a_track_number() {
        let mut track = track("Title", "Artist", "Artist", "Album", 1);
        track.track_number = None;

        assert_eq!(
            renamed_track_path(&track, false),
            Err(RenamePathError::MissingTrackNumber)
        );
    }

    #[test]
    fn renamed_track_path_requires_a_disc_number_for_multi_disc_albums() {
        let track = track("Title", "Artist", "Artist", "Album", 1);

        assert_eq!(
            renamed_track_path(&track, true),
            Err(RenamePathError::MissingDiscNumber)
        );
    }

    #[test]
    fn album_format_summary_distinguishes_one_format_from_mixed_files() {
        let mut m4a = track("First", "Artist", "Artist", "Album", 1);
        m4a.path = PathBuf::from("/music/01.m4a");
        let mut flac = track("Second", "Artist", "Artist", "Album", 2);
        flac.path = PathBuf::from("/music/02.flac");

        assert_eq!(album_format_summary(&[m4a.clone()]), "M4A");
        assert_eq!(album_format_summary(&[m4a, flac]), "MIXED");
    }

    #[test]
    fn rename_preview_identifies_unchanged_missing_and_conflicting_tracks() {
        let mut unchanged = track("First", "Artist", "Artist", "Album", 1);
        unchanged.path = PathBuf::from("/not-a-real-library/01_First.mp3");
        let mut missing_number = track("Second", "Artist", "Artist", "Album", 2);
        missing_number.path = PathBuf::from("/not-a-real-library/old.mp3");
        missing_number.track_number = None;
        let mut duplicate_first = track("Duplicate", "Artist", "Artist", "Album", 3);
        duplicate_first.path = PathBuf::from("/not-a-real-library/a.mp3");
        let mut duplicate_second = track("Duplicate", "Artist", "Artist", "Album", 3);
        duplicate_second.path = PathBuf::from("/not-a-real-library/b.mp3");
        let mut ready = track("Ready", "Artist", "Artist", "Album", 4);
        ready.path = PathBuf::from("/not-a-real-library/old-ready.mp3");

        let preview = build_rename_preview(
            vec![
                unchanged,
                missing_number,
                duplicate_first,
                duplicate_second,
                ready,
            ],
            false,
        );

        assert_eq!(preview.ready_count(), 1);
        assert_eq!(preview.skipped_count(), 4);
        assert_eq!(preview.plans[0].status, RenameStatus::Unchanged);
        assert_eq!(preview.plans[1].status, RenameStatus::MissingTrackNumber);
        assert_eq!(preview.plans[2].status, RenameStatus::Conflict);
        assert_eq!(preview.plans[3].status, RenameStatus::Conflict);
        assert_eq!(preview.plans[4].status, RenameStatus::Ready);
    }

    #[test]
    fn compact_preview_path_keeps_the_filename_and_meaningful_context() {
        let long_path = Path::new("/home/glenn/Downloads/Illmatic/1_Nas_Illmatic_TheGenesis.m4a");
        let mut expected = PathBuf::new();
        for component in long_path.components().take(3) {
            expected.push(component.as_os_str());
        }
        expected.push("…");
        expected.push("Illmatic");
        expected.push("1_Nas_Illmatic_TheGenesis.m4a");
        assert_eq!(
            compact_preview_path(long_path),
            expected.display().to_string()
        );
        let short_path = Path::new("/music/Illmatic/01_The_Genesis.m4a");
        assert_eq!(
            compact_preview_path(short_path),
            short_path.display().to_string()
        );
    }

    #[test]
    fn responsive_header_helpers_keep_state_readable_within_the_available_width() {
        let path = compact_header_path(
            Path::new("/home/glenn/Downloads/Illmatic/1_Nas_Illmatic_TheGenesis.m4a"),
            24,
        );
        assert!(path.starts_with("…/1_Nas_Illmatic"));
        assert_eq!(Line::raw(&path).width(), 24);

        let lines = wrap_header_tokens(
            vec![
                "VIEW: Albums".into(),
                "PLAYING: The Genesis".into(),
                "QUEUE: 12".into(),
                "FILTER: No release date".into(),
            ],
            24,
        );
        assert!(lines.iter().all(|line| Line::raw(line).width() <= 24));
        assert!(lines.iter().any(|line| line.contains("PLAYING")));
        assert!(lines.iter().any(|line| line.contains("QUEUE")));
    }

    #[test]
    fn help_controls_are_kept_in_sync_with_the_readme() {
        let readme = include_str!("../README.md");
        for (key, action) in HELP_CONTROLS {
            assert!(
                readme.contains(&format!("| `{key}` | {action} |")),
                "README is missing the help entry for {key}"
            );
        }
    }

    #[test]
    fn help_can_be_scrolled_and_closed() {
        let mut app = App::from_tracks(PathBuf::new(), Vec::new(), 0);
        app.help = Some(0);

        app.handle_help_key(KeyCode::Down);
        assert_eq!(app.help, Some(1));

        app.handle_help_key(KeyCode::Esc);
        assert_eq!(app.help, None);
    }

    #[test]
    fn path_inspector_navigates_paths_and_horizontal_overflow() {
        let mut app = App::from_tracks(PathBuf::new(), Vec::new(), 0);
        app.path_inspector = Some(PathInspector {
            paths: vec![
                PathBuf::from("/library/first/very-long-track-name.flac"),
                PathBuf::from("/library/second/another-long-track-name.flac"),
            ],
            selected: 0,
            horizontal_offset: 0,
        });

        app.handle_path_inspector_key(KeyCode::Right);
        assert_eq!(app.path_inspector.as_ref().unwrap().horizontal_offset, 8);

        app.handle_path_inspector_key(KeyCode::Down);
        let inspector = app.path_inspector.as_ref().unwrap();
        assert_eq!(inspector.selected, 1);
        assert_eq!(inspector.horizontal_offset, 0);

        app.handle_path_inspector_key(KeyCode::Esc);
        assert!(app.path_inspector.is_none());
    }

    #[test]
    fn musicbrainz_comparison_uses_the_selected_albums_metadata() {
        let mut track = track("Song", "Track Artist", "Album Artist", "Album", 1);
        track.release_date = Some("1994".into());
        let app = App::from_tracks(PathBuf::new(), vec![track], 0);

        let local = app.selected_local_album_metadata().unwrap();

        assert_eq!(local.title, "Album");
        assert_eq!(local.artist, "Album Artist");
        assert_eq!(local.genre.as_deref(), Some("Hip-Hop"));
        assert_eq!(local.release_date.as_deref(), Some("1994"));
        assert_eq!(local.track_count, 1);
        assert_eq!(local.paths, [PathBuf::from("1.mp3")]);
    }

    #[test]
    fn musicbrainz_genre_target_is_limited_to_the_selected_track() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![
                track("First", "Artist", "Artist", "Album", 1),
                track("Second", "Artist", "Artist", "Album", 2),
            ],
            0,
        );
        app.expanded_albums.insert(0);
        app.state.select(Some(2));

        let local = app.selected_local_album_metadata().unwrap();

        assert!(matches!(local.target, MusicBrainzTarget::Track));
        assert_eq!(local.paths, [PathBuf::from("2.mp3")]);
        assert_eq!(local.track_count, 2);
    }

    #[test]
    fn playback_queue_starts_at_the_selected_track_and_wraps_the_album() {
        let tracks = vec![
            track("First", "Artist", "Artist", "Album", 1),
            track("Second", "Artist", "Artist", "Album", 2),
            track("Third", "Artist", "Artist", "Album", 3),
        ];

        let queue = playback_queue(&tracks, 1);

        assert_eq!(
            queue
                .iter()
                .map(|track| track.title.as_str())
                .collect::<Vec<_>>(),
            ["Second", "Third", "First"]
        );
    }

    #[test]
    fn invalid_metadata_save_focuses_release_date_and_explains_the_problem() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![track("Song", "Artist", "Artist", "Album", 1)],
            0,
        );
        app.open_editor();
        let editor = app.editor.as_mut().unwrap();
        let release_date = editor.field_index("Release date").unwrap();
        editor.values[release_date] = "2024-13".into();
        editor.active_field = 0;

        app.save_editor();

        let editor = app.editor.as_ref().unwrap();
        assert_eq!(editor.active_field, release_date);
        assert_eq!(
            editor.validation_error.as_deref(),
            Some("Could not save: release date must use YYYY, YYYY-MM, or YYYY-MM-DD.")
        );
    }

    #[test]
    fn conversion_preview_shows_outputs_and_skips_unconvertible_sources() {
        let preview = build_conversion_preview(
            Path::new("/not-a-real-library"),
            &[
                PathBuf::from("/not-a-real-library/song.flac"),
                PathBuf::from("/not-a-real-library/already.m4a"),
                PathBuf::from("/outside-library/song.mp3"),
            ],
        );

        assert_eq!(preview.ready_count(), 1);
        assert_eq!(preview.skipped_count(), 2);
        assert_eq!(preview.plans[0].status, ConversionPlanStatus::Ready);
        assert_eq!(
            preview.plans[0].output.as_deref(),
            Some(Path::new("/not-a-real-library/song.m4a"))
        );
        assert_eq!(preview.plans[1].status, ConversionPlanStatus::AlreadyM4a);
        assert_eq!(
            preview.plans[2].status,
            ConversionPlanStatus::OutsideLibrary
        );
    }

    #[test]
    fn conversion_progress_counts_successes_and_failures() {
        let mut app = App::from_tracks(PathBuf::new(), Vec::new(), 0);
        let (sender, receiver) = mpsc::channel();
        app.conversion_progress = Some(ConversionProgress {
            total: 2,
            processed: 0,
            successful: 0,
            unsuccessful: 0,
            current_path: None,
            started_at: Instant::now(),
        });
        app.conversion_receiver = Some(receiver);
        sender
            .send(ConversionUpdate::Started(PathBuf::from("current.mp3")))
            .unwrap();
        app.refresh_conversion();
        assert_eq!(
            app.conversion_progress
                .as_ref()
                .unwrap()
                .current_path
                .as_deref(),
            Some(Path::new("current.mp3"))
        );
        sender
            .send(ConversionUpdate::Finished {
                source: PathBuf::from("failed.mp3"),
                result: Err("conversion failed".into()),
            })
            .unwrap();

        app.refresh_conversion();

        let progress = app.conversion_progress.as_ref().unwrap();
        assert_eq!(progress.processed, 1);
        assert_eq!(progress.successful, 0);
        assert_eq!(progress.unsuccessful, 1);
        assert_eq!(app.conversion_queue, [PathBuf::from("failed.mp3")]);
    }

    #[test]
    fn queue_key_toggles_a_track_and_advances_to_the_next_row() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![
                track("First", "Artist", "Artist", "Album", 1),
                track("Second", "Artist", "Artist", "Album", 2),
            ],
            0,
        );
        app.expanded_albums.insert(0);
        app.state.select(Some(1));

        app.enqueue_selected();

        assert_eq!(app.conversion_queue, [PathBuf::from("1.mp3")]);
        assert_eq!(
            app.selected_row(),
            Some(LibraryRow::Track { album: 0, track: 1 })
        );

        app.state.select(Some(1));
        app.enqueue_selected();

        assert!(app.conversion_queue.is_empty());
        assert_eq!(
            app.selected_row(),
            Some(LibraryRow::Track { album: 0, track: 1 })
        );
    }

    #[test]
    fn queue_key_on_an_album_toggles_all_eligible_tracks() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![
                track("First", "Artist", "Artist", "Album", 1),
                track("Second", "Artist", "Artist", "Album", 2),
            ],
            0,
        );

        app.enqueue_selected();

        assert_eq!(
            app.conversion_queue,
            [PathBuf::from("1.mp3"), PathBuf::from("2.mp3")]
        );

        app.enqueue_selected();

        assert!(app.conversion_queue.is_empty());
    }

    #[test]
    fn applying_a_filter_keeps_expanded_items_open() {
        let mut app = App::from_tracks(
            PathBuf::new(),
            vec![track("Title", "Artist", "Artist", "Album", 1)],
            0,
        );
        app.expanded_albums.insert(0);
        app.expanded_folder_groups.insert(0);
        app.filter_menu = Some(1);

        app.handle_filter_menu_key(KeyCode::Enter);

        assert!(app.expanded_albums.contains(&0));
        assert!(app.expanded_folder_groups.contains(&0));
    }
}

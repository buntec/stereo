import type { SortModelItem } from "./Types.tsx";

export const trackHeaders: Record<string, string> = {
  yt_id: "YouTube ID",
  title: "Title",
  artists: "Artist",
  label: "Label",
  release_date: "Release",
  genre: "Genre",
  bpm: "BPM",
  key: "Key",
  rating: "Rating",
  play_count: "Plays",
  last_played: "Last played",
  bp_id: "Beatport ID",
  sp_id: "Spotify ID",
  mb_id: "MusicBrainz ID",
};

export const TRACKS_DEFAULT_SORT: SortModelItem[] = [
  { colId: "release_date", sort: "desc" },
];

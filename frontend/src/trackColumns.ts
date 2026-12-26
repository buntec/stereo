import type { SortModelItem } from "./Types.tsx";

export const trackHeaders: Record<string, string> = {
  // Saved views can also reference backend fields without a visible header.
  yt_id: "YouTube ID",
  mix_name: "Mix",
  album: "Album",
  length: "Length",
  mood: "Mood",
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

export const trackColumnName = (field: string) =>
  Object.hasOwn(trackHeaders, field) ? trackHeaders[field] : "Unknown column";

export const TRACKS_DEFAULT_SORT: SortModelItem[] = [
  { colId: "release_date", sort: "desc" },
];

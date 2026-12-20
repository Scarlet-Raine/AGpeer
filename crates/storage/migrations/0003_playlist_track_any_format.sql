-- "Highest available quality" retries.
--
-- A retry that cannot satisfy the job's format filter relaxes it per track
-- instead of for the whole job: the flag lives with the track, so a playlist
-- can hold both strict and relaxed tracks and a resumed job keeps the filter
-- the user asked for. 0 = the track keeps the configured format.

ALTER TABLE playlist_tracks ADD COLUMN any_format INTEGER NOT NULL DEFAULT 0;

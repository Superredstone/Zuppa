-- What artists added to a root folder start with, as in Lidarr. A NULL profile is the default one.
ALTER TABLE root_folders
    ADD COLUMN quality_profile_id BIGINT REFERENCES quality_profiles(id) ON DELETE SET NULL,
    ADD COLUMN metadata_profile_id BIGINT REFERENCES metadata_profiles(id) ON DELETE SET NULL,
    ADD COLUMN monitor TEXT NOT NULL DEFAULT 'all',
    ADD COLUMN monitor_new BOOLEAN NOT NULL DEFAULT true;
CREATE TABLE root_folder_tags (
    root_folder_id BIGINT NOT NULL REFERENCES root_folders(id) ON DELETE CASCADE,
    tag_id         BIGINT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (root_folder_id, tag_id)
);

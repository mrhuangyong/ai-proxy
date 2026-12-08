-- Add sort_order for drag-and-drop provider card ordering in the UI.
ALTER TABLE providers ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;

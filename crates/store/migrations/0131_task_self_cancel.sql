ALTER TABLE task ADD COLUMN cancel_note TEXT NULL;
ALTER TABLE task ADD CONSTRAINT task_cancel_note_shape CHECK (
    cancel_note IS NULL OR (status = 'cancelled' AND char_length(cancel_note) BETWEEN 1 AND 200
                            AND cancel_note !~ '[\x01-\x1f\x7f-\x9f  ]'));
ALTER TABLE task DROP CONSTRAINT task_delivery_shape;
ALTER TABLE task ADD CONSTRAINT task_delivery_shape CHECK (
    CASE status
        WHEN 'running'   THEN delivery_status = 'none'
        WHEN 'cancelled' THEN (left(cancelled_by, 16) = 'capability-self:') = (delivery_status <> 'none')
        ELSE delivery_status <> 'none'
    END);

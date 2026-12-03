# Chat composer paste handling

The composer inserts a terminal paste event into the draft as a single edit. Newlines inside it stay in the draft. On Windows, Savfox negotiates bracketed paste and Win32 key reporting together so Shift+Enter still inserts a newline. Terminals without both capabilities deliver native key events and the composer can group rapid input with its paste-burst detector. The `disable_paste_burst` setting controls that detector.

Opening an external editor pauses terminal input. If a Windows paste frame is still incomplete after the handoff timeout, the composer keeps ownership and can receive the rest of the paste. On a successful handoff Savfox restores the terminal modes, ignores a plain Enter queued before the editor opened, and renegotiates paste support when the editor returns.

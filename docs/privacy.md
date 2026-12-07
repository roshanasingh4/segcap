# What the recorder leaves out

A recording becomes training data, so some things must never get into
it: passwords, and whatever is on the screen of a program the person
has said is off limits. This page says what the recorder leaves out
while it records, when, how it decides, and where it falls short.

Leaving out is done at capture time. What is left out is never written
to disk and never uploaded; nothing downstream can bring it back. (The
export has its own, separate switches for removing things from a
finished recording: see "Redaction" in [dataset.md](dataset.md).)

## Summary

| Situation | Keys | Mouse | Window name and title | Video | Audio |
| --- | --- | --- | --- | --- | --- |
| The keyboard focus is in a password field | counted only | recorded | recorded | recorded | recorded |
| The recorder cannot tell whether the focus is in a password field | counted only | recorded | recorded | recorded | recorded |
| A program on the never-recorded list is in front | counted only | counted only | `[redacted]` | black | silent |
| "Record only listed programs" is on and the program in front is not listed | counted only | counted only | `[redacted]` | black | silent |
| The PC is locked, or a Windows security prompt (UAC, Ctrl+Alt+Del) is open | not seen at all | not seen at all | `[redacted]` | black | silent |
| The recorder cannot tell which program is in front | counted only | counted only | `[redacted]` | black | silent |

"Counted only" means: the event stream says how many keys were pressed,
or how many times a mouse button or the wheel was used, in each second
or so. It does not say which keys, where the pointer was, or in what
order.

The rule behind every row is the same: **what is not known to be clear
is left out.** The recorder never records on a guess.

## Password fields

Always on. There is no setting for it; the settings window shows it as
a switch that cannot be turned off.

Keys pressed while the keyboard focus is in a password field are not
written as key events. Instead the stream gets a `redaction_started`
event with the reason `password_field`, `input_redacted` events that
count the presses, and a `redaction_ended` event when the focus has
left the field.

How a password field is recognised:

- **UI Automation.** The recorder asks Windows for the element that has
  the keyboard focus and reads its `IsPassword` property. Browsers,
  Electron applications, WPF, UWP and WinUI applications, Qt and most
  other toolkits report their password inputs this way.
- **The window style.** A classic Windows edit control with the
  `ES_PASSWORD` style is recognised at the key press itself, without
  waiting for an answer from anywhere.

The question goes to another program, which can be slow or hung, so it
is asked on a thread of its own and never holds up capture. What the
recorder does while it has no answer is the fail-closed part:

- A key is only recorded when the recorder **knows** the focus is not
  in a password field: it has an answer, the answer was asked for after
  the last thing that could have moved the focus, and it is less than
  one second old.
- A mouse click, Tab, Enter and Escape can all move the focus. After
  each of them the focus counts as unknown until a new answer is in,
  and the question is only asked 100 ms later, so the application has
  had time to move the focus. So is a focus change reported by Windows,
  another control getting the focus, and a change of foreground window.
- The focus is asked about five times a second even when nothing
  happened, which catches a page that moves the focus on its own.
- When no answer comes (the application does not answer within about
  400 ms, or does not support UI Automation at all), the last answer
  goes stale after one second and keys are left out until one arrives.
- Keys left out for this reason are marked `unknown_focus` instead of
  `password_field`, so a reader can tell "it was a password" from "the
  recorder could not tell".
- If UI Automation is not available at all, no key is recorded for the
  whole session, and the recorder says so in its notices.
- The release of a key follows its press: the last character of a
  password does not show up as a key release after the focus has moved
  on, and a Shift that was recorded going down is recorded coming up.
  That holds in every situation on this page: a key whose press is in
  the recording gets its release recorded even if a password field or a
  blocked program has come in between (its auto-repeats there are not
  recorded), so the recording never leaves a key down. A release whose
  press the recorder has no record of is dropped.
- A modifier key (Shift, Ctrl, Alt, the Windows key) whose press was
  left out is not reported as held on the keys that are recorded
  afterwards, for as long as it stays down.

The cost of this is visible in a recording: the first key or two typed
within about a tenth of a second of a click, Tab or Enter are often
counted instead of recorded. That is the price of not guessing.

Only keys are left out. The video still shows the field (with dots in
it), and mouse activity is recorded.

## Programs that are never recorded

Settings, "Never recorded". One program per line:

```
1Password.exe
msedge.exe: [InPrivate]
```

- A line names a program by the file name of its executable. Letter
  case does not matter, `.exe` can be left off, and `*` stands for any
  run of characters.
- A full path can be pasted: plain, in the double quotes that "Copy as
  path" adds, in single quotes, or as a `file:///` address. It is
  reduced to the file name, and the field shows the rule that way as
  soon as it is left:
  `"C:\Program Files\1Password\app\8\1Password.exe"` becomes
  `1Password.exe`.
- A line whose program part is not something a file can be called is
  refused with a message, not stored: an empty name, a name that is
  only wildcards, or one that still contains `\`, `/`, `:`, `"`, `<`,
  `>`, `|` or `?`. (The recorder cannot know whether a program of the
  given name exists; a misspelt name is stored and matches nothing.)
- Text after a colon restricts the rule to windows whose title contains
  that text (letter case does not matter, `*` is allowed).
- A rule with title text is applied on the safe side when the title is
  not known: a window of that program whose title is empty or cannot be
  read is left out. (A title is read whole, however long it is.)
- A dialog is judged by the window it belongs to as well as by its own
  title: "Save As", opened from an InPrivate window, is left out with
  it. If the title of that window cannot be read, the dialog is left
  out as well.
- Applications from the Microsoft Store run inside a window of
  `ApplicationFrameHost.exe`. The recorder looks up the application
  behind that window, so a rule names the application itself, for
  example `CalculatorApp.exe`. A frame whose application cannot be
  found is treated as a window that cannot be named (see "What happens
  in doubt").

"Add the built-in programs back" puts the entries of the built-in list
that are missing back at the end of the list and keeps everything else.

While a window that matches a rule is the foreground window:

- every video frame is black;
- the audio track is silent;
- keys, mouse buttons and the wheel are counted, not recorded; mouse
  movement is not recorded at all;
- the focus change onto the window is recorded with `[redacted]` in
  place of the program name and the window title, and without the
  window's position;
- the stream has a `redaction_started` event with the reason
  `blocked_app` at the start and a `redaction_ended` at the end.
  Neither says which program it was.

The list that ships with segcap:

| Rule | What it is |
| --- | --- |
| `1Password.exe`, `Bitwarden.exe`, `Dashlane.exe`, `Enpass.exe`, `KeePass.exe`, `KeePassXC.exe`, `keeperpasswordmanager.exe`, `LastPass.exe`, `NordPass.exe`, `Proton Pass.exe`, `RoboForm.exe` | Password managers that run as a program of their own |
| `CredentialUIBroker.exe` | The Windows sign-in prompt |
| `msedge.exe: [InPrivate]` | InPrivate windows of Microsoft Edge |
| `firefox.exe: Private Browsing` | Private windows of Firefox |

The list can be edited freely, emptied included. Banking is not on it
and cannot be: a bank is a web page in a browser, and nothing the
recorder can see tells a banking page from any other. To keep a browser
out of recordings, put the browser on the list.

### Record only listed programs

An optional second list turns the logic around: with "Record only the
programs listed below" switched on, a program that is **not** on that
list is treated exactly like one on the never-recorded list (the reason
in the events is `not_allowed_app`). The never-recorded list still
applies on top. The mode cannot be switched on with an empty list,
because nothing would be recorded.

In this mode doubt goes the other way round: an entry with title text
does not allow a window whose title is not known, and
`ApplicationFrameHost.exe` on the list allows nothing, because that one
program shows the windows of every Store application. List the
application itself.

### When it takes effect

The video thread looks at the foreground window once for every frame,
after it has taken the newest frame from the screen and before it
encodes anything. So:

- A frame is only encoded when a look at the foreground that was made
  after the frame was captured found nothing to leave out.
- From the first frame slot after a blocked window is seen in front,
  the video is black. With the usual 30 or 60 frames per second that is
  within one frame interval of the recorder noticing.
- A redaction ends later than its cause, never earlier. When the
  blocked window leaves the foreground, the video stays black until
  the recorder has a frame that was captured after that moment. If the
  screen does not change for a quarter of a second, the newest frame
  is taken to be what the screen shows. Keys, mouse and audio stay
  left out for exactly as long as the video is black, and the
  `redaction_ended` event marks that point: it carries the time of the
  first frame that shows the screen again, so no such frame lies
  inside the redaction.
- Before the recorder has looked at the foreground for the first time,
  nothing is clear: a session that starts with a blocked program in
  front starts black.
- The audio thread and the input hooks look at the foreground
  themselves as well, so they do not depend on the video thread. Audio
  is judged by when it was captured, not by when the recorder gets
  round to reading it: everything captured before the end of a
  redaction, and for a tenth of a second after it, is silent, however
  late it is read.
- The pointer's position is part of what is left out. Nothing about it
  is written before the first look at the foreground or during a
  redaction of everything.

A change to the lists in Settings applies at once, also to a recording
that is running: a program that was just added goes black with the next
frame.

## Locked PC and Windows security prompts

While the PC is locked, and while a secure desktop has the input (a UAC
prompt, Ctrl+Alt+Del), the recorder writes black frames and silence and
marks the stretch with the reason `secure_desktop`. Windows does not
deliver keys typed there to any program, the recorder included.

A lock is known from the Windows session notification. A secure desktop
is recognised by the input desktop not being the one the recorder runs
on, which is checked when there is no foreground window.

## When the recorder cannot tell

- **No name for the program in front.** Windows refuses the executable
  name of a few protected system processes. Such a window is left out
  like a blocked one, with the reason `unknown_app`.
- **No foreground window.** While one window is being activated there
  is, for a moment, no foreground window at all. That is not news about
  what is on the screen, so no redaction is started for 200 ms. Nothing
  new is shown in that time either: the video repeats the last frame it
  showed until a window is in front and has been judged. The shell's
  own surfaces (the notification centre, flyouts of the notification
  area) can leave the foreground empty for longer. After 200 ms every
  window that can be seen on the screen is judged instead: if none of
  them is blocked and every one can be named, the screen is recorded;
  if one is blocked, the video is black with its reason; otherwise, and
  when no window can be seen, it is left out (`unknown_app`). A key
  pressed meanwhile is judged by the newest such look if it was made
  at most 150 ms before; without one the screen counts as unknown. See
  "Identifying the window in front" in [capture.md](capture.md).
- **A window that cannot be judged yet.** Two kinds of window are in
  front before the recorder can say which program they belong to: the
  frame of a Store application whose content does not exist yet, until
  the application has been named from its package (usually well within
  a tenth of a second), and a
  program that reports its file name in the short form (`1PASSW~1.EXE`)
  until the long name has been looked up. They are treated like "no
  foreground window": nothing new is shown and keys are not recorded
  for up to 200 ms, and a window that is still not known then is left
  out (`unknown_app`), with either kind of list.
- **No title for the window in front.** See "Programs that are never
  recorded": a rule that depends on the title leaves the window out.
- **No answer about the focus.** See "Password fields": keys are left
  out (`unknown_focus`).

## What is written about a redaction

Three kinds of event, described field by field in
[dataset.md](dataset.md) under "Redacted while recording":

- `redaction_started` and `redaction_ended`, with a `reason` and a
  `scope` (`keys` or `all`);
- `input_redacted`, the counts.

None of them contains a program name, a window title, a key code or a
pointer position. At most one redaction is open at a time; one that
blacks the video replaces one that only leaves out keys.

A recording is cut into segments, and a segment can be lost. So that
each one says by itself whether it begins inside a redaction, a
redaction that is still open when a segment starts is announced again
as that segment's first event (`redaction_started` with
`continued: true`). The start and the end of a redaction are also the
last events the recorder gives up when it cannot write fast enough:
they are held and offered again until they are written. In an exported
dataset every redaction is an episode of kind `redacted`, is listed in
the manifest, and no action is derived from it.

The recorder's live statistics carry the reason of the open redaction,
the number of redactions so far and the number of black frames. The
recorder window shows a line while something is left out, and so does
the tray tooltip.

## Where it is set

- **In the app:** Settings, "Never recorded". Stored with the other
  settings as `redaction` (`blocklist`, `allow_only`, `allowlist`).
  A settings file from before this existed gets the built-in list. In
  a settings file that was edited by hand, a rule that cannot be used
  is dropped and the app says which; every other rule stays, and so
  does "record only listed programs", even if its list is left empty
  by this (nothing is recorded then, until a program is added).
- **`segcap-rec record`:** `--block RULE` adds a rule to the built-in
  list, `--allow RULE` switches to recording only the named programs.
  Both can be repeated; a rule is written `program.exe` or
  `program.exe:text`.
- **As a library:** `RecorderConfig::redaction`, and
  `RecorderHandle::set_redaction_rules` while recording.

## Known limitations

These are real. Read them before relying on the feature.

- **A blocked program is hidden only while it is in front.** The whole
  frame goes black when a blocked window is the foreground window.
  When another window is in front, a blocked program that is still
  visible behind or beside it is in the picture, and so is its content
  on a second monitor that is being recorded. The recorder does not
  mask individual windows. Two things would: asking Windows to exclude
  specific windows from capture, and capturing chosen windows instead
  of the monitor. Neither is built.
- **It goes by the foreground window, and learns of a change a moment
  after it happens.** A frame that was captured in the instant between
  a blocked window coming to the front and the recorder's next look at
  the foreground is not shown (the look comes after the capture), but a
  blocked window that comes to the front and leaves it again entirely
  between two looks, which are one frame interval apart, is not noticed
  at all, and a frame captured in that time is recorded.
- **The end of a redaction relies on timing.** When the screen has not
  changed for a quarter of a second after a blocked window left the
  foreground, the newest captured frame is shown. This assumes that
  Windows delivers a changed screen to the recorder within that time.
- **Sound is all or nothing.** The audio track is the system's output,
  a mix of every program. It cannot be separated: sound from a blocked
  program is recorded while that program is not in front, and sound
  from other programs is silenced while it is.
- **A rule names a file name, nothing more.** A copy of a program
  under another name, or a portable build whose executable is called
  something else, is another program to the recorder and needs its own
  rule. The recorder does not look at publishers, signatures or
  folders. (A program started through its short "8.3" path is known by
  its long name. If the file system does not give the long name, for
  example because a folder on the way cannot be read, the short name
  is what the rules see.)
- **A Store application is named from its package, or else waits for
  its content.** The application behind an `ApplicationFrameHost.exe`
  window is named from the frame's AppUserModelID and the package's
  manifest, which does not wait for the application to start. When the
  family has several packages the newest one decides, and packages of
  that version that disagree name nothing. Once the application's own
  window is in the frame, its process decides; a process that cannot
  be read is unknown, whatever the package said. A frame without that
  id, or whose package names no executable, is judged by its content
  window once that exists: until then the last frame is repeated for
  200 ms, then the video is black with the reason `unknown_app`. The same holds for a frame that never gets content the
  recorder can find. This errs towards leaving out; it cannot show a
  blocked application under the host's name. The lookup is made ahead
  of time (when the frame host creates or shows a frame, usually some
  tens of milliseconds before it is in front, and the manifests of the
  user's packages are read when the recording starts), so that the
  answer is ready when the frame comes to the front. The answer is used
  only for the same frame with the same AppUserModelID, read again when
  the frame is in front, and only for half a second; otherwise the frame
  is looked up then, as before. So the list of the family's packages
  that names a frame may be up to half a second old: an update of the
  application that finishes in that half second can have the frame
  judged by the older package's executable until the application's own
  window is in the frame, and then its process decides. Otherwise the
  decision is the same as without the read-ahead, and it still errs
  towards leaving out: a read ahead that fails is not remembered, and a
  frame that cannot be named is black after the grace.
- **A dialog that another program shows is judged on its own.** The
  owner's title is only used when owner and dialog belong to the same
  program. A file picker that Windows runs in a process of its own for
  a private browser window carries neither the browser's name nor its
  title.
- **Windows without a title.** For a program that has a rule with
  title text, a window with an empty title is left out, since an empty
  title is also what a title that cannot be read looks like. Such a
  program's menus and popups are judged by the window that owns them
  when they have an owner with a title; one that has none and no title
  is black. The same goes for a dialog whose owner has no title: with
  a rule that depends on the title it is black, whatever its own title
  says.
- **Private browser windows are recognised by their title only.** Edge
  and Firefox name them in the window title. Chrome's Incognito windows
  carry no such mark and cannot be told from normal ones; put
  `chrome.exe` on the list to leave Chrome out entirely. The titles are
  the English ones; on a Windows in another language the marker in the
  title may differ, and the rule has to be adjusted.
- **Password managers inside a browser are not recognised.** A browser
  extension is part of the browser's window. The password fields it
  fills are still recognised as password fields.
- **Title rules need the title to say so.** A rule with text after the
  colon matches only while the window title contains that text. Many
  programs change their title with the document or the page.
- **A password field that does not say it is one is not recognised.**
  Detection relies on the application reporting the field as a password
  through UI Automation, or on the classic `ES_PASSWORD` style. A field
  that a program draws itself and reports as plain text, a terminal
  asking for a password, a game, or a remote desktop or virtual machine
  window (where the field is in another computer) are typed into in the
  clear. Pause input logging (the shortcut works from any program)
  before typing a secret anywhere that is not an ordinary password
  box.
- **A password that is shown is in the video.** Only keys are left out
  for a password field. If the "show password" control is used, the
  text is on the screen and in the recording.
- **A focus that moves without any signal is noticed late.** When a
  program moves the focus into a password field by itself and Windows
  does not report the move, the recorder finds out from the answer to
  its next question. The questions are a fifth of a second apart, and
  an answer takes as long as the program takes to give it, up to 0.4 s
  each. A question that was already under way when the focus moved
  still describes the old place. So the delay is the rest of that
  question, the pause, and the next question: about a fifth of a second
  with a program that answers at once, and at most about one second
  with a slow one (an answer is never trusted for longer than that).
  Keys typed in that time are recorded.
- **The release of a held key is recorded during a redaction.** A key
  that went down in the clear and comes up while a password field or a
  blocked program has the focus has its release recorded, with its
  time. Which key it is was already in the recording.
- **Programs that answer slowly lose keys.** While an application does
  not answer the focus question, keys typed into it are counted, not
  recorded. In an application that never answers, no key is recorded.
- **Asking has a cost for the program asked.** Some programs, Chromium
  based browsers among them, build their accessibility information
  only when something asks for it, which costs them some memory and
  CPU while the recorder runs with input logging on. With input logging
  paused the question is not asked.
- **Elevated programs.** Windows does not deliver input from a window
  of an elevated program to the recorder at all (see `input_blind` in
  [capture.md](capture.md)). Nothing typed there is recorded; the video
  is recorded unless the program is on the list.
- **Earlier recordings are not changed.** The rules apply from the
  moment they are saved.

## How this is verified

- The decisions (what is left out, when a redaction starts and ends,
  which events are written, every fail-closed rule above) are plain
  code without any Windows in it, in
  `crates/segcap-capture/src/redaction.rs` and
  `crates/segcap-core/src/redaction.rs`, with unit tests that run on
  every platform, a randomised test of the invariants among them.
- The export side (events, manifest, episodes, actions) is tested in
  `crates/segcap-core`.
- The Windows code that feeds those decisions (reading the foreground
  window, UI Automation, the black frame, the silent audio) is compiled
  and linted for Windows on every change, and exercised on a Windows
  runner by `scripts/ci-redaction.ps1`: a window types into a plain
  text box, a password box and under a blocked title, and the script
  checks the events and the pixels. That step reports without failing
  the build for now, because a hosted runner does not always let a
  window take the foreground. What it could not check on a run it says
  as a "NOT CHECKED" warning on that run, so a pass that checked
  nothing does not look like one that did.
- The ordinary capture check, `scripts/ci-capture.ps1`, puts a window
  of its own in front and fails when more than a tenth of the frames
  it recorded are black, so that it cannot pass on a recording of
  nothing. `segcap-bench` refuses to report numbers from a run that
  was mostly black for the same reason.
- Not covered by any automated check: the silent audio (runners have
  no audio device), the secure desktop, Store applications, dialogs
  and their owners, short path names, and how individual third-party
  programs report their password fields. These need a look on a real
  Windows machine.

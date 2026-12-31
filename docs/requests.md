# Requests

What has been asked for and whether it shipped. Tick an item when it is on main and installed.

## Playback

- [x] Quick Look, a tab switch, leaving columns and opening in another app pause the video that plays

## Rules for every feature below

- The budgets in `design.md` hold after each merge: first frame under 200 ms, first names under
  50 ms, 0% idle CPU, no missed frames scrolling 100k entries, under 150 MB.
- A feature nobody has turned on or opened costs nothing: no thread, no watcher, no D-Bus call, no
  process, and nothing before the first frame.
- Nothing that can block runs on the main thread. Per-file work (tags, Git, extra columns) is
  asked for only for rows on screen, batched, cancelled when the folder changes.
- A feature whose tool or service is missing on the machine does not show.
- One place per command: action, menu, app menu and shortcuts sheet agree.

## A. Drives and servers

- [x] Unmounted drives in the sidebar, mounted on click, encrypted ones ask for the passphrase
- [x] Connect to Server (SFTP, SMB), with recent servers
- [x] Tailscale machines in the sidebar
- [x] Format a drive
- [x] Write an ISO to a USB drive

## B. Finding and arranging

- [ ] Filter the current folder in place
- [ ] `/` starts a search
- [ ] Search inside files
- [ ] Group by
- [ ] Choosable columns, media metadata columns included
- [ ] View settings remembered per folder

## C. Commands on files

- [ ] Copy To and Move To
- [ ] Paste clipboard text or an image as a new file
- [ ] Tags and ratings
- [ ] Other Application in Open With
- [ ] A job queue that shows waiting jobs and removes them
- [ ] Custom menu actions
- [ ] Convert images and video
- [ ] Send with LocalSend and Taildrop
- [ ] Send with AirDrop and Quick Share, through PolyDrop's D-Bus service. The sheet and its rules are in
  Dwerg's `docs/design/nearby-sharing.md`. LocalSend and Taildrop go in the same sheet
- [ ] Dropbox status and share link

## D. Panes

- [x] Split view, with copy and move to the other pane
- [x] Terminal panel that follows the folder

## E. After A to D

- [ ] Git status on files
- [ ] Browse archives as folders
- [ ] Translations

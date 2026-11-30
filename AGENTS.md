# Notes for AI agents

## Writing for users

The README, release notes (`docs/release-notes/`), `debian/changelog` and
AppStream release descriptions are read by users, not developers. Keep them
short and plain, and follow [docs/release-notes/README.md](docs/release-notes/README.md):

- Say what the user notices, not how the code works.
- One short sentence per item. Link to a doc for the details. First drafts
  are almost always too wordy, so cut each item down before showing it.
- No em dashes, no jargon, and don't explain design decisions.
- Don't join two sentences with a colon or semicolon. Use a period. A colon
  before a list, a command or a code block is fine.
- Leave out CI, test and internal changes.

Code comments and docs aimed at developers (like `docs/flatpak-design.md`) can
go into as much detail as they need.

## Pull requests

Write the PR description in this shape. Use bold labels, not `#` headings, and
keep every item to one short line:

```markdown
**Problem**
- What was wrong, or a link to the issue

**Changes**
- One line for each change

**Tested**
- What you actually ran, and on which system
```

- Under Tested, only list what you really ran. Write "Not tested" if you
  didn't test it.
- If the change could affect any of these, say which ones you checked and
  which ones still need checking:
  - Logging out and back in
  - The native package and the flatpak
  - Sleep and wake
  - Plugging and unplugging an external monitor
- Say what changed, not how it works. The commits and code comments hold the
  details.
- The same writing rules as above apply: no em dashes, and no sentences joined
  with a colon or semicolon.

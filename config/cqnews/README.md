# Captain's Quarters news

Every `.txt` file in this folder is one story on the big holoscreen in your
Captain's Quarters (the scrolling news ticker). The screen shows the 15 newest.
Clicking a story opens it in the in-game browser.

Edit, add or delete files while the server runs: changes show up within a few
seconds the next time a client asks (re-enter the Captain's Quarters).

A story file looks like this:

    Title: Jita 4-4 undock goes up in flames again!
    Date: 2026-11-09 07:30
    System: Jita
    Region: The Forge

    First paragraph of the story.

    A blank line starts a new paragraph.

- `Title` and `Date` are required. `Date` is UTC, `YYYY-MM-DD HH:MM`; newest first.
- `System` and `Region` are optional.
- The file name (letters, digits, `-` and `_`) becomes the story's link.
- The holoscreen reads Western European characters only (cp1252); anything
  else in a title shows as `?` there. The browser page shows every character.

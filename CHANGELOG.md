# Changelog

Each release on GitHub shows the section for its version.

## v1.3.0

Updates work again. FotMob closed the way in that v1.2.2 and older use, so they stop with an error. The app now reads the
pages that everybody can open. Thanks to @3v1n0, who reported it and found the cause (#8, #9).

### Added
- PES 2021 without patches: the app finds the game's files in the `Data` folder and in the data packs. It also knows the
  clubs that the game has under an invented name, such as "CHELSEA B" or "LOMBARDIA NA". This hasn't been tried on a real
  unpatched game yet: look at "Preview changes" first, and tell us on GitHub when something is wrong.
- The full report lists the players who came into the starting eleven of each club and those who left it, and the clubs
  with a new formation. The idea and the first version are from @3v1n0 (#12).
- An update right after "Preview changes" uses what the preview has read. Before, it read everything again.

### Changed
- The T99 patch is no longer supported. FL Daily Edit is for Football Life and for PES 2021 without patches.
- Players of up to 23 years stay at their club when its squad on FotMob doesn't have them, unless the news says that they
  left. Most squad lists leave out the academy, and many talents were released for it.
- Clubs that were promoted or relegated also find their league in a save that is several seasons old. When your game
  lacks some of the clubs, the others still move. Before, one missing club left both leagues as they were.
- One club that can't be read no longer ends the update. It goes on without that club, and a warning names it.
- The progress bar shows how far the update really is. Before, it hardly moved while the pages were read, which takes most
  of the time.

### Fixed
- Far fewer players are mixed up with others of a similar name. The app now also compares country, height, age and
  position, and looks at a player's own club first.
- PES 2021: players are found by their names in our letters. Before, the app read the Japanese names in the game's files
  and missed many.
- A player whom FotMob calls by another name than the game stays at his club, such as Pedro Gonçalves, who is "Pote"
  there. Before, he was released. Thanks to @3v1n0 for the case (#10).
- Clubs are no longer mixed up with their women's, youth or second team, or with a club of the same name in another
  country. The country and the squad on the club's own page decide.
- A transfer or loan counts from the day it starts. Before, a move announced for January could be made in November.
- A new signing isn't released again because the squad on FotMob doesn't have him yet.
- A club with 40 players gets its new signing when somebody else leaves in the same update.
- A player gets his real shirt number also when a teammate whose number nobody knows has it. The teammate gets a free one
  from 50 up.
- When you go back to an older copy of your save, the next update makes the transfers again.
- A path you type or paste for the save or the game folder is used once you press Enter or click elsewhere. Before, it was
  ignored without a word.
- When the save or the game folder of the last time is gone, the app takes the one it finds.
- The report also lists the players who stay at a club although its squad on FotMob doesn't have them, with the reason.

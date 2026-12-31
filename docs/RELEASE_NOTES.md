# OmniDownloader — Release notes

**Latest version:** 1.7.0 (2026-12-30)  
**Greek version:** [RELEASE_NOTES.el.md](RELEASE_NOTES.el.md)

If the two languages are different, the English text applies.

The newest version is first. The section of version 1.0.0 describes the full
product.

---

## Version 1.7.0

**Date:** 2026-12-30

The on-air output format did not change. The folders did not change. To
upgrade, run the new Setup on the server
([Administrator Guide](ADMIN_GUIDE.md) §2.2). The database and the settings of
version 1.6.0 stay. The service makes a backup of the database at the first
start.

**After the upgrade, these things are different without a change of a
setting:**

- most videos of an unknown player do not wait for approval (§1);
- a repaired video can go to the delivery folder without five approvals, when
  the evidence agrees (§1). This applies only when the repair is set to `hold`;
- a file without sound from a player waits for approval, also when MCR approved
  that player before (§1).

### 1. Fewer approvals

- Before, each video from a player that the system did not know waited for
  approval. Now the system looks at the evidence and delivers the video by
  itself.
- The system asks MCR only when there is a doubt:
  - the file has no sound, or only the picture was found;
  - the video is very short and can be an advertisement;
  - the player does not show one specific video;
  - the article has players from different sites;
  - MCR rejected the last video from that player.
- The card tells you why the video waits.
- A video that was delivered in this way shows the button «Λάθος βίντεο». Press
  it when the video is wrong: the next videos from that player wait for
  approval.
- A video that the language model found always waits. A long video waits for
  your choice, as before.
- To go back to approvals only, set `repair.auto_approve` to `false`
  (Administrator Guide, §5.5).

### 2. Full quality from more players

- Some players hide the address of the full video. The system then found one
  low-quality version of the picture, without sound. Now it finds the full
  list and takes the best picture together with its sound.

### 3. Approval in the Email tab

- Open a video that waits, and its preview opens in the same place. The buttons
  «Κατέβασμα» and «Λάθος βίντεο» are on the same card.
- The video that you watch continues when the list is updated.
- The button «Έγκριση → Dalet» is now **«Κατέβασμα»**: it puts the file into the
  delivery folder. It never copied the file to Dalet.

Refer to the User Guide, §4.5.

### Known limits

- The system knows a video by what the page and the file show. It does not
  know what the picture shows. A wrong video is possible: use «Λάθος βίντεο».
- When an article has more than one unknown player from the same site, the
  system takes the video of the first one. The history shows a warning.

---

## Version 1.6.0

**Date:** 2026-12-30

The on-air output format did not change. The folders did not change. To
upgrade, run the new Setup on the server
([Administrator Guide](ADMIN_GUIDE.md) §2.2). The database and the settings of
version 1.5.0 stay. The service makes a backup of the database at the first
start.

**After the upgrade, these things are different without a change of a
setting:**

- a download with a missing part is not delivered: the system tries it again
  (§2);
- a job that a crash or a restart stopped does not start again without a limit
  (§2);
- the history gives a warning for a source without sound or with a hole (§2).

The button «Ingest στο Dalet» (§4) is off until the administrator sets it to
on.

### 1. Posts of Facebook, Instagram and X

- The system finds each video of an Instagram or X post, also when the post
  starts with photos. Each video becomes one job (`1A`, `1B`, …).
- The system downloads the videos of a public Facebook post with an album, also
  in a public group. It never takes a video of a different post on that page.
- A post that has no video says so: only photos, only a link, or a sign-in is
  necessary. Before, some of these jobs gave a wrong reason.
- The system does not look for a video on the page of a platform. Before, a
  post with only a link could give the video of a different person.

### 2. Downloads you can trust

- When a part of a video does not arrive, the attempt fails and the system
  tries again. Before, the video could have a hole and no message.
- When the source itself has a hole, the system delivers the video. The history
  shows a warning with the time of the hole.
- When the source has no sound, the system delivers the video with silent
  tracks, as before. The history now shows a warning.
- When you ask for "the first 2 videos" of an article, the system counts each
  video one time. Before, it could deliver the same video two times.
- When a platform refuses downloads for some time, its jobs wait in the queue.
  The videos of the other sites continue.
- A job that a crash, a restart or the sleep of the computer stopped starts
  again only while it has attempts and is not older than the limit (2 hours).
  After that, it goes to «Χρειάζονται έλεγχο».

### 3. Videos attached to a mail

- The system keeps the attached file while its job waits for a person.
- When the download of an attachment fails, the system tries again for 2 hours.
  Then the card tells you what to do.

### 4. «Ingest στο Dalet» (experimental, off by default)

- The administrator can set a folder that Dalet reads. The button «Έγινε
  ingest» then becomes **«Ingest στο Dalet»**: the system copies the file into
  that folder. Then it moves the original into `Ingested`.
- The original moves only after the copy is complete. The system never replaces
  and never deletes a file in the folder of Dalet.
- If a copy fails, the original stays in its folder and the card shows the
  reason.

Refer to the Administrator Guide, §5.3a, and to the User Guide, §4.4.

### 5. The desk and the Admin pages

- The header and the tabs stay on the screen when you scroll.
- «Αναίρεση» does not start the sound for the video that you bring back.
- A double click does not close the question that it opened.
- The videos that the system offers show the end of their address, so you can
  tell them apart.
- A wide table in **Admin** scrolls in its own card. The page does not move to
  the side.
- The test of a folder answers in the language of the page.

### 6. Under the hood

- The database library (SQLite 3.54.1) and the browser library are new. This
  closes the security notice RUSTSEC-2026-0459.

### Known limits

- «Ingest στο Dalet» was tested with a folder on a local disk, not with a real
  Dalet folder on the network. Test it with one video before you use it.
- The system makes one copy to Dalet at a time. A copy has no time limit: a
  network folder that does not answer holds the copies that wait.
- The system cannot download a Facebook post that needs a sign-in.

---

## Version 1.5.0

**Date:** 2026-12-22

The on-air output format did not change. The folders did not change. To
upgrade, run the new Setup on the server
([Administrator Guide](ADMIN_GUIDE.md) §2.2). The database and the settings of
version 1.4.0 stay.

**After the upgrade, two things are different without a change of a setting:**

- a video longer than 30 minutes waits for MCR (§1);
- if the language model is on, the system also sends it the titles and the
  descriptions of the links (§3).

You can set the two of them to off.

### 1. Long videos: the whole or a piece

- The system does not send a video longer than 30 minutes by itself. The video
  waits in the group **«Μεγάλα βίντεο: ολόκληρο ή κομμάτι;»** until a person
  selects. There is no time limit for the selection.
- **«Ολόκληρο ή κομμάτι…»** opens a window with the video and a row of its
  frames. Set the start and the end with the two handles, with the keys **I**
  and **O**, or type the times.
- If the mail contains times, the window shows them. It does not apply them by
  itself.
- For a video longer than 3 hours, you can send only a piece. Before, the
  system refused such a video.
- The system keeps the downloaded video for 3 days. After that, it downloads
  the video again when you select.
- The administrator can change the limit of 30 minutes, or set it to 0 to stop
  the question.

Refer to the User Guide, §4.4.

### 2. Preview

- **«Προεπισκόπηση»** plays a downloaded video in the browser, before or after
  the delivery, while the system keeps the file. You can make the window
  larger. The preview sends nothing.

### 3. Names from the link

- The system reads the title of each link: articles, YouTube, Instagram,
  Facebook, TikTok and others. For a post, it reads the text of the post.
- The card shows this title below the file name, when the name does not already
  say it.
- When the language model is on, it uses this title for a better file name. If
  the journalist wrote a name, its first word stays first.
- An open mail can show one sentence with the tag «AI»: what the journalist
  asks for. It is information only.

### 4. The language model: use and limit

- For Claude, the system now uses the interface of Anthropic directly, with the
  same key. A part of each question is kept at the provider and costs less the
  next time.
- One mail is at most one question. There is a limit of 300 questions each day.
  The administrator can change it.
- **Admin** shows the use of today and of the last 30 days, with an estimated
  cost for Claude Haiku 5.5.

### 5. Videos of articles on unknown sites

- Some sites show our browser a check for human visitors in place of the
  article, or do not show the video of the article. The system now also reads
  the text of the article from the public WordPress interface of the site, if
  there is one. It then downloads the videos of that text, for example a
  YouTube video.
- The system never tries to pass a check for human visitors. If there is no
  other way, the job shows this reason (`SITE_CHECK`) and tells MCR what to do.
- The system finds more videos on sites that are made with a page builder.

### Known limits

- You can send only one piece from each job.
- You cannot cut a video that is already delivered.
- The kept original of a long video can use many GB. Keep sufficient free space
  for the long videos of 3 days.

---

## Version 1.4.0

**Date:** 2026-12-22

The on-air output format did not change. File names and folders did not
change. To upgrade, run the new Setup on the server
([Administrator Guide](ADMIN_GUIDE.md) §2.2). The database and the settings of
version 1.3.0 stay.

### 1. The Email tab shows first what needs you

- The mail of today is in groups: **«Θέλουν εσάς»** (they need you),
  **«Ίσως ζητούν κάτι»** (they possibly ask for something), **«Σε εξέλιξη»**
  (in progress) and **«Έτοιμα για ingest»** (ready for ingest).
- Finished mail and mail without a video are in two folded lines at the end:
  **«Τελείωσαν»** and **«Χωρίς βίντεο»**.
- The full list of today is always on page 1.
- «Ίσως ζητούν κάτι» shows mail without a video whose text is about video,
  the archive or Dalet, or that names a network folder. Such mail is never
  folded.
- A mail that you retry today stays in the list of today.
- The rows have fewer colours and labels. The opened mail did not change.
- «Καθαρισμός λίστας» is now in **«Περισσότερα»**. The button «Αρχειοθέτηση
  όλων» on the line «Τελείωσαν» archives only the mail of that line.

Refer to the User Guide.

### 2. Recommended rejection

- When the system is sure that a mail is not a video request, the row shows
  **«Απόρριψη · δεν είναι βίντεο»** and the reason.
- One button on the line «Χωρίς βίντεο» rejects all the recommended mails.
  «Αναίρεση» brings them back.
- The system never recommends the rejection of mail from the station or from a
  journalist of the roster.
- The system keeps a record of each rejection for 365 days: the mail, the
  time, who did it, and if it was a recommendation.

### 3. The system suggests what to ignore

- After you reject three mails of the same outside sender, and no mail of that
  sender had a video, the desk asks if it must ignore that sender from now on.
- The system makes a rule only when you press «Ναι, να αγνοούνται».
- Ignored mail stays in «Αγνοημένα». You can remove the rule.

### 4. All the videos of an article

- When an article contains more than one video, the system now also downloads
  the videos of the site's own player. Before, it only offered them.
- The system does this only when all these conditions are true:
  - the video is in the text of the article;
  - the video is a player, not a link;
  - the system knows its length;
  - it is not the same video as a different one of the article.
- Videos in side columns, in cards of other articles, advertisements and live
  streams do not download. The system offers or refuses them, as before.
- A short clip on a page with video advertisements waits for MCR.
- The system reads all the YouTube links in the text, not only the first.

### 5. Corrected: own videos of many Greek sites were refused

- Earlier versions refused each video that some sites keep on their own
  server. The reason was an error in the system: a rule of the Greek
  advertisement list against one old picture blocked the full site.
- This applied to about 200 sites, for example newsit.gr, in.gr, protothema.gr,
  skai.gr, kathimerini.gr, gazzetta.gr, zougla.gr, newsbomb.gr and neakriti.gr.
- The system now blocks only the picture or the folder that the rule names.
- Videos from YouTube, X, Facebook and other platforms did not have this
  problem.

### 6. More sites, less delay

- The system can read more players that it does not know. Their video waits
  for the approval of MCR, as before.
- When a site refuses the request (403), the system tries one more time as a
  browser. It does not do this for YouTube, X, Facebook and the other
  platforms.
- When the page has shown its video, the system does not wait the full time.
- Some short videos failed with the error «Read fewer samples» or lost their
  last two frames. This is corrected.
- When a second journalist asks for the same video, the system uses the file
  that it already downloaded. Each journalist gets an own file with an own
  name, as before.

### 7. Performance settings

- **Admin → Settings → Performance** is new. You can set how much of the
  processor the encoder uses, its priority, and how many videos it encodes at
  the same time.
- The button **Speed test** measures this PC. The system also does the test
  one time, at night, when there is no job. It then sets one or two encodes at
  the same time. It never changes a number that you set.
- Decoding with a graphics card is possible, but it is off. A graphics card can
  decode a damaged video incorrectly and give no error.
- Encoding now has a lower priority than the other programs of the PC.

Refer to the Administrator Guide.

---

## Version 1.3.0

**Date:** 2026-12-21

The on-air output format did not change. To upgrade, run the new Setup on the
server ([Administrator Guide](ADMIN_GUIDE.md) §2.2).

This version changes the names of the delivered files and, when the day
folders are on, the folders in the watchfolder (§1 and §2). The system still
never overwrites a file in the watchfolder.

This version also finds more article videos, and it names them better.

### 1. File numbers have two digits

- The story number in a file name now has a minimum of two digits: `1`
  becomes `01`, `3A` becomes `03A`. The number `12` stays `12`.
  Example: `01A_PAPADAKI_FOTIA.mxf`.
- Files that an earlier version delivered keep their names (`1A_…`).
- The system still knows the old names. Jobs that were in the queue before
  the upgrade continue correctly.
- The test file of the setup wizard is now `01_MCR_OMNIINGEST_TEST.mxf`.

### 2. Each mail has its own folder

This applies only when the switch **A subfolder per journalist and day** is
on (Administrator Guide §2.1a).

- The videos of each mail go into their own mail folder in the day folder of
  the journalist: `<NN>_<SUBJECT>\`. Example:
  `PAPADAKI_2026-12-18\01_EPITHESI_STI_RIAZAN\01_PAPADAKI_RIAZAN.mxf`.
- NN is the number of the mail among the mails of that journalist on that
  day: `01`, `02`, … Each day starts again at `01`.
- SUBJECT is the subject of the mail in Latin letters, without `RE:` or
  `FW:`.
- A mail with one video also gets a mail folder.
- The date of the folder is the date that the mail arrived. A video of that
  mail that the system delivers after midnight also goes into that folder.
- A video with no mail (MCR, `/user`, the browser extension) goes directly
  into the day folder, as before.
- When the switch is off, all files stay at the top level of the watchfolder,
  as before.

Refer to the User Guide §1.

### 3. The LLM assist helps to find the journalist

- A mail can name a different journalist than the sender. Examples:
  «ΣΤΟ ΟΝΟΜΑ ΤΗΣ …» (in the name of), «ΓΙΑ ΤΟΝ/ΤΗΝ …» (for), «εκ μέρους …»
  (on behalf of), «για λογαριασμό …» (for).
- «εκ μέρους …» and «για λογαριασμό …» in the text have the same function as
  «ΓΙΑ …».
- If the rules cannot find that person on the roster, and the LLM assist is
  on, the system asks the model.
- The system uses the answer only if all these conditions are true:
  - the answer is a journalist of the roster;
  - the words of the mail name that journalist.
- The videos then go to that journalist immediately. They do not wait for
  MCR. The open mail shows the note of the LLM assist.
- Usual words such as «για την Περιφέρεια» (for the Region) do not move a
  mail.
- If the model is off or does not answer, the mail stays with the sender.

Refer to the User Guide §4.3.

### 4. Videos take the headline of the article

- If the mail gives no keyword for a link, the system reads the headline of
  the linked page. The keyword is the first word of the headline and the
  first name in it. Example: Ρωσία … Ζαπορίζια gives `ROSIAZAPORIZIA`.
- The system removes the name of the site and words such as «Δείτε βίντεο»
  (Watch the video) first.
- The system reads the headline also when the LLM assist is off.
- If the page does not answer, the keyword comes from the link, as before.
- When the job starts, the system tries one more time: first the headline,
  then the title from yt-dlp. The card then shows the new name. The job
  history shows "Named from the page title".
- The system never changes a name that you typed or changed. It never
  changes the name of a video that is ready or in the watchfolder.

Refer to the User Guide §1.

### 5. More article videos are found

- The system now downloads a Telegram video in an article.
- The system now downloads the video of the Daily Mail player.
- Some news sites show cards of other stories lower on the page. The system
  never takes the video of such a card as the video of the story. If the page
  has only such videos, the job goes to «Χρειάζονται έλεγχο» (Need checking).
- Some sites (for example euronews) play a smaller copy of the video. When
  the page also names the full-quality file (for example 1080p), the system
  downloads the full-quality file.
- The system finds the text of more articles. Thus it finds the video of the
  story on more sites.

### 6. Unknown players wait for MCR

- An article can show its video in a player of a different site that the
  system does not know. The system tries such a player last.
- A video from such a player waits under «Για έγκριση» (For approval).
- When you approve it, the next videos from the same player host go directly
  to the watchfolder.
- When you reject such a video, or when you use «Επόμενη επιλογή» (Next
  option), the videos from that host wait again.
- The administrator can make the system forget a host: Admin → Sites →
  "Video players learned from MCR" → **Forget**.

Refer to the User Guide §4.5 and the Administrator Guide §5.5.

### 7. Clear answers when no video is found

- Sometimes the browser sees no video on the page. Sometimes the system
  refuses a general list of videos that yt-dlp gives for the page. In these
  cases the job shows a clear line on the desk. The line gives only the host
  and the path of the page.
- The system does not offer the refused videos to MCR.
- Some pages play their video in a player from a different site that the
  downloader does not know. When such a job fails, the message names the host
  of that player.
- The message then tells MCR what to do: download the file by hand and give
  it to the desk manually.
- The system records that player host. Thus MCR can teach the system this
  player with a later approval (§6). The administrator sees the host on the
  Admin → Sites → "Video players learned from MCR" card.

### 8. Upgrade notes

- At the first start, the database upgrades by itself: migrations 50, 51 and
  52 run one time. Before that, the
  service writes a backup of the database, as always (Administrator Guide
  §2.2). You do not have to do an action.
- The upgrade keeps your settings, users and history.
- Only for a test (development) database: if it ran an early test version of
  the mail-folder change, delete it and start with a new one. This does not
  apply to a server that runs an official release.

---

## Version 1.2.0

**Date:** 2026-12-18

The on-air output format did not change. Delivery to the watchfolder did not
change. To upgrade, run the new Setup on the server
([Administrator Guide](ADMIN_GUIDE.md) §2.2).

This version does not change the database. The upgrade keeps your settings,
users and history.

This version changes the MCR desk (`/mcr`). All the functions of the desk
stay.

### 1. The «Εισερχόμενα» (Inbox) tab opens on today

- When the desk opens, only the mails of today show.
- Each earlier day is one line. The line shows the date, the number of mails
  («N email») and the number that still need MCR («N θέλουν προσοχή»).
- Click the line to open the day in place. Click it again to close the day.
- A filter other than «Όλα» (All), or a search, shows the matching days open.
- The day changes at 00:00.

### 2. Sounds and numbers count today's videos

- The alert sound and the reminder (10 minutes by default) count only the
  videos that the system made today, or that MCR tried again today.
- Between 00:00 and 02:00, a video made in the last two hours also counts.
- The number of «Χρειάζονται έλεγχο» (Need checking) and of the filter
  «Θέλουν προσοχή» (Need attention) counts only today's items. The older
  items that wait show beside it as a grey «+N παλαιότερα» (+N older). They
  make no sound.
- The older videos stay in the lists and in the line of their day.
- A video that you hid, removed or archived never makes a sound.

### 3. «Χωρίς βίντεο» (No video)

- A mail goes into one line «Χωρίς βίντεο» at the end of its day when all
  these conditions are true:
  - the system made no video from it;
  - no journalist of the roster sent it;
  - the open mail offers no link to download.
- The line shows the senders and «δεν χρειάζονται ενέργεια» (no action
  necessary). Click the line to see the mails.

### 4. «Απόρριψη» (Discard) has a menu

- «Απόρριψη» is now a neutral button, not red. A click on it discards the
  mail immediately, as before.
- The arrow «▾» beside it opens a menu:
  - «Απόρριψη αυτού του email» (discard this mail);
  - «Απόρριψη και αγνόηση του …» (discard and ignore this address) and
    «Απόρριψη και αγνόηση όλου του …» (discard and ignore the full domain);
  - «Κανόνας για τα επόμενα…» (a rule for the next ones): the rule window.
- The two «Απόρριψη και αγνόηση» lines show only on a mail with «Χωρίς
  δημοσιογράφο» (No journalist). One click makes the ignore rule and discards
  the mail.
- The system does not make this rule for a journalist of the roster or for an
  address of the station. For these senders, use the rule window.
- «Αναίρεση» (Undo) takes back the discard and the rule together.
- When you discard mail from the same sender a second time in one day, the
  answer offers «Αγνόηση και των επόμενων» (Ignore the next ones too).

### 5. The answer shows where you click

- After an action, the row or the card becomes one line: ✓, what occurred and
  «Αναίρεση». The line stays for 8 seconds. A bar shows the time.
- The time stops while the pointer or the focus is on the line.
- If the row is not on the screen, the answer shows at the bottom centre.
- While the pointer or the focus is in the list of mails, no row moves. New
  mail waits in the line «↑ N νέα email» (N new mails). Click it to show the
  new mail. After 30 seconds the new mail comes in by itself. Urgent mail does
  not wait.

### 6. The buttons of a video are the same on each tab

- A video has the same buttons on «Εισερχόμενα», «Σε εξέλιξη»,
  «Χρειάζονται έλεγχο» and «Ολοκληρωμένα».
- First is the next step, in the colour of the state of the video (for
  example «Δοκιμή ξανά» or «Έγινε ingest»). Then «Άλλος σύνδεσμος…» and
  «Άνοιγμα συνδέσμου». At the right are «Ολοκληρώθηκε» and
  «Περισσότερα ▾» (More).
- «Περισσότερα ▾» holds the other actions, always in the same order. Each
  line has one line of explanation. «Ακύρωση» (Cancel) and «Αφαίρεση»
  (Remove) are red and last.
- Each tab offers the same actions as before.
- Only «+ Προσθήκη συνδέσμου» (Add link) is a filled cyan button. Red is only
  for an action that throws work away.

### 7. Keys

- **E** discards the mail that has the focus. The answer and its «Αναίρεση»
  show on the row.
- **Z** does the «Αναίρεση» of the last action. Push **Z** again for the
  action before it, while its «Αναίρεση» shows.
- The letter keys now also work when the keyboard is set to Greek.
- There is no key for «Έγινε ingest». It moves files, thus it stays a click.

### 8. The top of the screen

- «Προσοχή» (Attention) shows one line for each problem. «Τι κάνετε ▸» (What
  to do) shows the action.
- You can fold «Προσοχή» into one line. It opens again by itself when a new
  problem comes, or when a problem becomes worse.
- A check that is down always shows in «Προσοχή», for all persons. A problem
  that stops the videos cannot be folded.
- The number on the health pill counts the problems in «Προσοχή»: each check
  that is down, the problems of MCR, and the problems of the mail and of the
  browser.
- «Διαχ. N» (Admin N) beside it counts the other problems of the
  administrator, while the check is degraded. When the check is down, it goes
  to «Προσοχή». Their lines are in the panel of the pill.
- The tabs stay at the top when you scroll. A «?» button on each tab tells
  what the tab shows.
- The list starts higher on the screen.

### 9. Messages

- The messages of the desk show at the top right, below the tabs. They no
  longer cover the buttons of the rows.
- News about videos is an amber line: a video that needs you, a health
  problem, a mail with failures, the reminder. It has «Προβολή» (View) to go
  to the item. It goes away by itself after 15 seconds. A maximum of two show.
- A red message is only for an action of yours that failed. It stays until
  you close it with «✕».
- The reminder tells how many videos wait for you, and for how long.
- The sounds did not change.

### 10. Easier to read

- Grey rows keep the contrast of their text.
- Fields, and the videos that wait, are easier to see.
- Small buttons are larger.
- «Υπόμνημα» (Key) opens the list of the status marks.

### 11. For the administrator

- There is no change to the database, to the delivered format or to the
  watchfolder.
- MCR can take back, with «Αναίρεση», an ignore rule that it made a short
  time before. The audit log records this as «Mail rule #N '…' taken back».
  Refer to the Administrator Guide §6.4.

### 12. Known limits

- A video from the day before does not ring or remind if its automatic
  retries end more than two hours after the system made it. It counts in
  «+N παλαιότερα» and shows in the line of its day.
- Between 00:00 and 02:00, a video from the evening before can leave the
  two-hour margin in the same 5 seconds in which a new video fails. The
  sound for the new video then does not play. The reminder (10 minutes by
  default) tells you about it.
- There is no key for «Έγινε ingest» on purpose: it moves files.

Refer to the User Guide §4.

---

## Version 1.1.5

**Date:** 2026-12-17

The on-air output format did not change. To upgrade, run the new Setup on the
server ([Administrator Guide](ADMIN_GUIDE.md) §2.2).

This version does not change the database. The upgrade keeps your settings,
users and history.

### 1. Articles with a Connatix player (for example Gazzetta)

- On some articles, the video of the story is in a Connatix player. The
  system reads the video of that player in a second look at the page.
- Before, when that second look failed, the system could deliver a different
  video from the page (for example a promotion). The log file showed no
  message.
- Now the system tries each step two times. If it still cannot read the video
  of the story, the job goes to «Χρειάζονται έλεγχο» (Need checking). The
  system delivers nothing.
- The card then shows: «Το βίντεο του άρθρου είναι σε player που δεν
  διαβάστηκε αυτόματα· δεν παραδόθηκε τίποτα, για να μην πάει λάθος βίντεο.
  Ανοίξτε τον σύνδεσμο και ελέγξτε το βίντεο. Το «Δοκιμή ξανά» ξαναδιαβάζει
  τη σελίδα.»
- Open the link and check the video. Push «Δοκιμή ξανά» (Try again) to read
  the page again.
- The log file shows a warning.
- Pages without such a player did not change.

### 2. «Έγινε ingest» (Ingest done): «Αναίρεση» (Undo)

- A file in `Ingested` can have the same name as the file of a different job.
  This can occur when a person deleted the first file manually.
- «Αναίρεση» no longer takes the file of a different job as the file of
  this job. The message then tells you that the file is gone.
- This also applies when you push «Έγινε ingest» again after a crash of the
  service.
- The messages of «Αναίρεση» show the file path with one type of separator.

### 3. X (Twitter) posts with more than one video

- The links on the desk no longer show the internal mark `#omni-item=N`. The
  file name tells the videos apart (1A, 1B, …).
- This removes the known limit of version 1.1.4 (§6).

Refer to the User Guide §5.

---

## Version 1.1.4

**Date:** 2026-12-11

The on-air output format did not change. To upgrade, run the new Setup on the
server ([Administrator Guide](ADMIN_GUIDE.md) §2.2).

The database upgrades by itself at the first start, with three small
changes. Before that, the service writes a backup of the database, as
always (Administrator Guide §2.2).

### 1. «Ολοκληρώθηκε» and «Αρχειοθέτηση» on a video

- Each video now has «Ολοκληρώθηκε» (Done) and «Αρχειοθέτηση» (Archive)
  beside «Αφαίρεση» (Remove).
- «Ολοκληρώθηκε» tells the system that the video is done. A download that
  runs stops first. The system does not send a file to Dalet.
- On a video that waits for a manual check, «Ολοκληρώθηκε» asks you first.
  It then closes the video as delivered by hand. There is no «Αναίρεση»
  (Undo) for this.
- «Αρχειοθέτηση» moves a finished video out of the list. It stops nothing
  and deletes nothing.
- «Αφαίρεση» did not change.
- In all other conditions, «Αναίρεση» on the message at the bottom cancels
  the action.

### 2. A mail completes by itself; colours and short lines

- A mail is complete by itself when the system delivered each video of it.
- The colour of a line tells the state:
  - done: one green line;
  - failed: red;
  - waits for approval: amber;
  - cancelled: grey.
- A video that the system works on, and each item that needs MCR, keeps its
  full height.
- A failed video in a mail keeps the mail red.

### 3. «Έγινε ingest» (Ingest done)

- After you drag a delivered file into Dalet, push «Έγινε ingest».
- The file moves into the sub-folder `Ingested`, inside the folder where the
  system delivered it. The row becomes one blue line.
- Thus the delivery folder shows only the files that still need ingest.
- «Αναίρεση» moves the file back. It never replaces a file. If a file with
  the same name is in the folder again, the file stays in `Ingested`, and the
  message tells you this.
- The button is only on videos that the system delivered. It is not on a
  video that a person closed by hand.
- The system never deletes a file in `Ingested`.
- The system does not use a name again that is in `Ingested`. A new delivery
  of the same video gets `_2`.
- «Έγινε ingest (n)» on a mail marks all the delivered videos of that mail.

**CAUTION:** Do not set the delivery folder to a folder that Dalet scans
together with its sub-folders. Dalet can then ingest the files in `Ingested`
a second time.

### 4. The same video two times

- A mail that a person forwards again does not queue the same videos again
  for the same journalist. The new links in that mail go into the queue.
- When a different journalist sends the same video, that journalist always
  gets a separate delivery. The card shows «Ίδιο βίντεο με #N» (Same video
  as #N).

### 5. «ΓΙΑ …» (for a colleague)

- A journalist on the roster can write that the video is for a colleague:
  «ΓΙΑ …» (for …), also in Latin letters. The system then files the videos
  under the colleague.
- This occurs only when exactly one person on the roster has that surname.
- The mail stays with the sender in these conditions: a first name only, a
  place name, «κ.» (Mr / Ms) with a name, or two possible persons.
- The open mail shows where the name came from.

### 6. X (Twitter) posts with more than one video

- A direct link to a post with 2 to 10 videos now gives all the videos (1A,
  1B, …).
- Known limit: on the desk, the link of video 2 and of each video after it
  ends in `#omni-item=N`.

### 7. Fixes

- Some sites show their video through an advertising player that the ad
  blocker stops (this was found on gazzetta.gr). The system now gets the
  video of the story, with the ad blocker on.
- Some Instagram videos failed at the last step (re-wrap: "Read fewer
  samples than expected"). This is fixed. The format did not change.
- A mail that failed just before midnight, and that the system read again
  after midnight, is no longer lost with no message.
- When the result of a delivery is not known, the file can be in the
  delivery folder. You cannot remove, cancel or mark such a video as done. A
  video in «Χρειάζονται έλεγχο» (Need checking) for a delivery that is not
  confirmed can still be closed or removed, as before.

### 8. Speed

- The desk opens immediately after a start of the service. Each health line
  shows "checking" until its start-up check ends.
- During that short time, the tool installation, the yt-dlp update and the
  delivery-folder setting answer "try again".
- The service reads mail every 10 seconds by default (before: 20 seconds). A
  value that you set stays.
- The system asks yt-dlp one time for each link, not many times.
- The loudness measurement no longer uses an encoder slot.
- The speed of the conversion did not change.

### 9. For the administrator: «Ημερολόγιο βοηθού (LLM)»

- A new card, «Ημερολόγιο βοηθού (LLM)» (Assist journal), is in /admin →
  «Συντήρηση» (Maintenance).
- It has one line for each mail where the assist was necessary, was off, or
  failed. It also shows the names that MCR changed later. It gives counts
  and a CSV file.
- It keeps only codes and names from the roster. It never keeps the text of
  a mail.
- The system deletes lines older than 90 days.
- Use it to find the rules to make better.
- A model answer that is not valid is no longer written to the log file.

Refer to the User Guide §3.1, §4.3 and §4.4, and the Administrator Guide
§2.2, §5.4, §6 and §8.

---

## Version 1.1.3

**Date:** 2026-12-11

The on-air output format did not change. To upgrade, run the new Setup on the
server ([Administrator Guide](ADMIN_GUIDE.md) §2.2).

### 1. «Απόρριψη» on a mail

- «Απόρριψη» (Discard) is a new button on each mail of the «Εισερχόμενα» tab.
  One click is sufficient. No window opens.
- It stops and hides each video of the mail that is not finished. It moves
  the mail to the new filter «Αρχειοθετημένα» (Archived).
- The videos that the system delivered stay in the watchfolder. A video that
  the system delivers to Dalet at that time does not stop. The message tells
  you this.
- Nothing is deleted.
- «Αναίρεση» (Undo) on the message at the bottom puts the mail back. The
  videos that waited or ran go back into the queue.
- On an archived mail, «Επαναφορά» (Restore) puts the mail back, with
  exactly the videos that «Απόρριψη» stopped. These videos stay «Ακυρώθηκε»
  until you push «Δοκιμή ξανά».
- While a mail is archived, the system does not read it again, and you
  cannot queue a link from it. This also applies to **Reprocess** in /admin.
  Do «Επαναφορά» first.

### 2. «Καθαρισμός λίστας»

- «Καθαρισμός λίστας» (Clean the list) is a new button at the top of the
  «Εισερχόμενα» tab. It moves each *finished* mail to «Αρχειοθετημένα».
- A window first shows the number of mails. You must confirm.
- A mail is finished when each of its videos is delivered, cancelled,
  removed, or failed and cleared by MCR. A mail with no videos is also
  finished. The mail itself must have no failure and no links that wait past
  the limit of 100 videos.
- A mail stays in the list if it has a video that waits, downloads, goes to
  Dalet, needs a check, or failed and is not cleared. A mail that failed, or
  that has links that wait past the limit, also stays.
- It stops nothing, deletes nothing and changes no video.
- «Αναίρεση» on the message puts back all the mails of that batch.

### 3. Nightly archive of finished mail

- A new maintenance task, `mail_archive`, runs each night at 00:30. It moves
  to «Αρχειοθετημένα» each finished mail with no activity since before
  today.
- Thus the main list shows today, and the mail that is not finished.
- The database keeps all mail and all jobs.

### 4. The service reads mail only from today 00:00

- After an outage, a restart, an upgrade or a new install, the service
  never reads mail that arrived before today 00:00 (local time).
- A service that ran at midnight still reads the last minutes of the day
  before.
- Result: if a person moves a mail of an earlier day out of Junk, the
  service does not read it. MCR does that mail by hand.
- `omni-ingest mail-ingest --eml` has no such limit. A second reading that a
  person asks for («Να διαβαστεί ξανά» on the desk, **Reprocess** in /admin)
  also has no such limit.

### 5. Upgrade

- Setup keeps the settings, the users, the rules and all the job history.
- After the upgrade, the service does not read old mail again.
- The main list can show many old mails after the upgrade. Push «Καθαρισμός
  λίστας», or wait for the nightly task.

Refer to the User Guide §4.3 and the Administrator Guide §2.2, §5.2 and §7.

---

## Version 1.1.2

**Date:** 2026-12-10

The on-air output format did not change. To upgrade, run the new Setup on the
server ([Administrator Guide](ADMIN_GUIDE.md) §2.2).

### 1. Two-word surnames on the People tab

- The **Import** button on the People tab now accepts a surname with two
  words or with a hyphen. For example, «Νέα Κρήτη» becomes `NEA-KRITI`.
  Before, the import refused it. This also applies when you restore a backup.
- The import refuses two surnames that are different only by `-` or `_`
  (`NEA-KRITI` and `NEA_KRITI`). The two names give the same file names.
- File names and day folders use `_`: for example `NEA_KRITI_2026-12-10`.

### 2. «Αφαίρεση» on the desk

- «Αφαίρεση» (Remove) is now also on a job that waits or runs. It stops the
  job and removes the card from the lists.
- The job stays in the history. «Επαναφορά» (Restore) shows it again.
- «Αναίρεση» (Undo) on the message at the bottom puts the job back as it was.
  A job that waited or ran goes back into the queue.
- You cannot remove a job while the system delivers its file to Dalet, or
  after the delivery. The desk tells you this.
- In an open mail, «Εμφάνιση αφαιρεμένων (n)» (Show removed) shows the removed
  videos of that mail, each with «Επαναφορά».

Refer to the User Guide §4.4.

### 3. Mail ignore rules

Some mail never has a video for the news: notices from a transfer service,
newsletters, alerts. An ignore rule stops such mail before the parser makes
jobs from it.

- **Built-in rules.** Four rules are on after the upgrade. The administrator
  can switch each one off in /admin. The administrator cannot change or
  delete a built-in rule.
  - Notices from a transfer service about files that the station sent: «sent
    successfully», «about to expire», «your transfer was sent», «storage is
    full». A mail «X has sent you files» still makes jobs.
  - Notices about the delivery of advertisements (DIGI8 and similar).
  - Pinterest and bulk newsletters from outside the station.
  - Alert services (hamogelo.gr).
- **A mail that a rule matches** makes no jobs. The system does not keep its
  attachments. The mail goes to the new filter «Αγνοημένα» (Ignored) on the
  «Εισερχόμενα» tab, in grey, with the name of the rule. It is not in «Όλα».
  - «Επεξεργασία κανονικά» (Process normally) reads the mail as usual. This
    is not possible after MCR queued a link from that mail by hand.
  - MCR can still queue one link of the mail by hand.
- **«Αγνόηση και των επόμενων»** (Ignore the next ones too). This MCR button
  on an open mail opens a window. It has the sender, a phrase of the subject,
  a tick for all mail from the domain of the sender, and the number of the
  past mails that the rule finds.
- **Safety:**
  - A built-in rule never ignores a mail from a journalist on the roster or
    from a station address.
  - A built-in rule never ignores a mail that makes a job, or a mail with
    links that wait for MCR. Links to the site of the service itself (for
    example Pinterest) are the exception.
  - A rule never changes a job that exists. It applies only to new mail.
  - The system refuses a rule for the whole domain of a public mail provider
    (for example gmail.com). For a domain with more than one sender, the rule
    must have a phrase.
- **The card «Mail ignore rules»** (Admin → Maintenance) lists the rules, with
  the number of matches and the last match. Add, edit, switch off and delete
  a rule there.

Refer to the Administrator Guide §6.4 and the User Guide §4.3.

---

## Version 1.1.1

**Date:** 2026-12-10

- The **Import** button on the People tab now also accepts a plain list of
  journalists: a JSON list or a CSV file saved from Excel (surname, full
  name, email). The list only adds people. It does not remove anybody, also
  when **Replace** is selected.
- A Greek surname in an imported file becomes the Latin name that the file
  names use (for example ΠΑΠΑΔΑΚΗ becomes PAPADAKI).
- A file that the panel cannot import now gives a clear message. Before,
  the panel showed only «Το αίτημα απέτυχε».

---

## Version 1.1.0

**Version:** 1.1.0  
**Date:** 2026-12-09

The on-air output format did not change. To upgrade, run the new Setup on the
server ([Administrator Guide](ADMIN_GUIDE.md) §2.2). Setup keeps the
settings, the database and the service account.

### 1. The tray icon

- A new icon next to the clock of the server shows the state of the service:
  - green: the service runs;
  - grey: the service is stopped;
  - amber: the service starts or stops, or the icon cannot read the state.
- The icon starts at sign-in for each user. Setup adds the sign-in entry
  `OmniIngest-Setup.exe --start-tray`. No console window opens.
- The menu has «Άνοιγμα MCR», «Άνοιγμα Admin», «Εκκίνηση υπηρεσίας»,
  «Διακοπή υπηρεσίας», «Επανεκκίνηση υπηρεσίας» and «Κλείσιμο εικονιδίου».
  «Διακοπή υπηρεσίας» asks first.
- Setup gives the signed-in (interactive) users of the server the right to
  start, stop and query this one service. No UAC prompt opens. The owner of
  the station decided this.

**CAUTION:** Each person who signs in on the server can stop ingest. While
the service is stopped, no video is delivered.

- Setup closes the tray icons before an upgrade replaces the files.
- Corrected: an upgrade added the service permission entries again each time.
  After a change of the service account, the old account kept control of the
  service. Setup now adds no duplicate entry, and it removes the entry of the
  old account.

Refer to the Administrator Guide §2.6 and the User Guide §4.12.

### 2. Mail parsing

- A name in the subject («ΘΕΜΑΤΑ <name>») has priority. If two persons in
  the roster have that first name, the recipients in the forwarded header
  decide.
- A roster journalist can forward a mail that a different roster journalist
  wrote. The files then get the name of the original writer. This applies
  only to a real forward: a `Fw:` or `Πρ:` prefix, or a forward header at the
  top of the mail. The service finds the writer by the address or by the
  surname. A first name alone is not sufficient.
- A numbered list in a story («1. … 2. …») is story text. It does not start
  new stories, unless an item has its own link.
- «ΓΙΑ ΠΛΑΝΑ: ΠΑΡΑΠΑΝΩ ΒΙΝΤΕΟ» points to the link above it.
- A name that two persons share no longer gets the false note «δεν είναι στη
  λίστα». The new note gives the persons that the name can be.

Refer to the User Guide §4.3.

### 3. Day folders in the watchfolder

- The **Watchfolder** card has a new switch, «Υποφάκελος ανά δημοσιογράφο και
  ημέρα» (A subfolder per journalist and day). It is off by default.
- When the switch is on, files go to
  `<watchfolder>\<JOURNALIST>_<YYYY-MM-DD>\`. The date is the local date at
  delivery. `MCR_<YYYY-MM-DD>` holds the jobs with no journalist.
- Use the switch for a plain folder that persons open manually. Turn it off
  when the path is the Dalet watchfolder.
- With the switch on, **Test** also checks the right to make folders.
- The nightly staging clean-up also looks into the day folders of the last 14
  days.
- If MCR deletes a day folder before the service confirms a delivery into it,
  the job goes to review.

Refer to the Administrator Guide §2.1a and the User Guide §1.

### 4. Admin commands without administrator rights

An admin command in a PowerShell without administrator rights now tells you
to run it as administrator. Before, it showed a folder error that did not
help (`os error 183`). Refer to the Administrator Guide §9.

### 5. yt-dlp and Deno recover by themselves

- If yt-dlp is missing, the service puts back the previous build or installs
  yt-dlp again. This occurs at start-up, and after a job that did not find
  yt-dlp.
- A new yt-dlp build must answer `--version` before the service uses it.
- Two failed update runs in a row make the `maintenance` health line red. The
  line goes to the Event Log.
- If the download of a new build fails, the service tries again after 2
  hours, a maximum of 3 times.
- A missing Deno makes the `deno` health line red.
- After 3 failed repairs in a row, the service tries a repair a maximum of
  one time each hour.

Refer to the Administrator Guide §3.

### 6. Adblock lists

- The service refuses a downloaded list that is empty, that is HTML, that is
  smaller than its minimum, or that has less than half of the rules in the
  cache. The list in use stays.
- A list that really became smaller is accepted when the cached copy is 7
  days old.
- New health line `adblock`: the age of each list and the reason for a
  refusal. The line is green when the updates are off. It is amber before the
  first update.

Refer to the Administrator Guide §7 and §8.

### 7. Edge and Chrome

- If one browser does not start, the service tries the other brand one time,
  with its own profile. It remembers the browser that started.
- The `browser` health line names the browser in use.

### 8. One try with the nightly yt-dlp

- yt-dlp can fail to read a link (`NO_STREAM_FOUND`, `UNSUPPORTED_URL`,
  `VIDEO_UNRESOLVED`). Such a job gets one more try with the nightly build of
  yt-dlp.
- The service downloads the nightly build when a job needs it, into
  `bin\yt-dlp.nightly`, a maximum of one time in 6 hours. It verifies the
  build first.
- The live yt-dlp does not change.
- The try is off when the automatic yt-dlp updates are off.
- The audit log records «nightly yt-dlp used for <platform>».

Refer to the Administrator Guide §3.

### 9. No connection to the local network

- The headless browser, yt-dlp (also its ffmpeg segment downloads), the
  ffprobe of the repair gate and the cookie test reach mailed links only
  through a local egress proxy.
- The proxy refuses private and LAN addresses on each connection, also after
  a redirect.
- The headless browser also has WebRTC and preconnects locked.
- If the proxy cannot start, the job tries again later. The service never
  connects directly.
- New health line `egress`.

**NOTE:** A machine policy that forces a browser proxy (`ProxyMode` or
`ProxyServer`) has priority over this protection. Ask IT to check it on the
MCR server.

Refer to the Administrator Guide §5.1.

### 10. New in the Administrator Guide

- §5.2 *Read a different mailbox*: the service can read a second mailbox, for
  example the master mailbox of the desk, instead of a forward.
- §11 *A forgotten administrator password*: the recovery with
  `omni-ingest admin` in an elevated PowerShell.

---

## Version 1.0.0

**Version:** 1.0.0  
**Date:** 2026-12-07

### 1. What the product does

OmniDownloader is a media ingest service for a television newsroom.
Journalists send links and video files by mail, or paste links into a web
page. The service finds the video, downloads it and converts it to the
broadcast format of the station. Then it checks the result and puts the file
into the Dalet playout watchfolder. MCR operators monitor all jobs on one
desk page. The service is one program (`omni-ingest.exe`) and runs as a
Windows service.

### 2. The on-air output format

Each delivered file has this format. You cannot change it in the settings.

| Item | Value |
|---|---|
| Video | MPEG-2 4:2:2, 50 Mbps constant bit rate (CBR), 1920×1080 |
| Frame rate and scan | 25 fps, interlaced, top field first (TFF) |
| GOP | 12 |
| Pixel format and colour | `yuv422p`, Rec.709 |
| Audio | 8 mono PCM tracks, 24-bit, 48 kHz |
| Loudness | EBU R128, −23 LUFS |
| Container | SMPTE RDD9 OP1a MXF, wrapped with `bmxtranswrap` |
| Delivery | Atomic: a hidden `.tmp` file, then a rename. The service never overwrites a file in the watchfolder. A second file with the same name becomes `…_2.mxf`. |

A compliance check examines each file before delivery. A file that does not
agree with the format never goes into the watchfolder. It goes to review.

### 3. Main features

**Mail ingest (Microsoft Graph).**

- The service reads one Microsoft 365 mailbox through Microsoft Graph. By
  default it has read-only access.
- A deterministic parser finds the journalist, the story numbers, the
  keywords and the links. An optional language model helps only with the
  journalist and the keyword.
- Video attachments, Outlook forwards, Safe Links and file-locker links are
  accepted. Signatures and quoted old links are ignored.

**Web links and the headless browser.**

- yt-dlp downloads from video platforms. Cookie jars of the station unlock
  sites that need a sign-in.
- For news articles, a headless Edge or Chrome finds the video of the story.
  It ignores widgets, promos and the videos that the site shows on many
  articles.
- One-file shares on Dropbox, Google Drive, OneDrive and SharePoint download
  by themselves. Other file lockers wait for MCR.
- The service never connects to an internal network address for a job.

**The repair ladder.** When the usual path finds no video on a page that
shows one, the service tries learned recipes for that site. A repaired video
waits for MCR approval before delivery. Each night, canary pages test the
sites, and the service repairs broken sites before a journalist needs them.

**The MCR desk (`/mcr`).** The «Εισερχόμενα» tab shows each mail with its
text and its videos. The «Χρειάζονται έλεγχο» tab is a work list, grouped by
the action that MCR must do. The desk also has approvals, a late strip,
sounds, keyboard use and a wall board (`/board`). All text is in Greek.

**The Admin page (`/admin`).** A first-setup wizard, the roster of
journalists, cookies, the toolchain, settings, maintenance, site health and
the repair statistics. The page is in Greek, with an English switch.

**The user page (`/user`).** A journalist sends one link or a maximum of 20
links, monitors the submissions and cancels a waiting job. The page also
has «Αποσύνδεση από όλες τις συσκευές».

**Windows service and Setup.exe.** Setup installs, upgrades, changes the
service account and uninstalls. An unattended install is available. The
service runs as `NT SERVICE\OmniIngestService` by default. Windows starts it
again after a failure. An upgrade that does not start puts back the previous
version.

**Alerts in the Windows Event Log.** A red health line, videos that wait for
a person, and a mailbox that does not answer go to the Application log
(source `OmniIngestService`).

**Archive.** The service keeps the downloaded source of each delivered job
for 14 days, with a `.json` sidecar.

**Maintenance.** Nightly tasks back up and check the database, update yt-dlp
and the blocklists, remove old data, and test the sites and the cookies.

### 4. Safety behaviours

These behaviours prevent a wrong file or a second copy on air.

- **Loudness.** A loudness measurement that fails or stops at its time limit
  fails the job (`TRANSCODE_FAILED`, with the usual second route, then
  review). Only a clip with silent sound is delivered without loudness
  correction.
- **Long sources.** The service refuses a source longer than 3 hours
  immediately after the probe (`SOURCE_TOO_LONG`, no retry).
- **MCR re-runs.** «Δοκιμή ξανά», «Χρήση αυτού του συνδέσμου» and «Νέα λήψη»
  are refused with «Αυτός ο σύνδεσμος είναι ήδη η εργασία #N.» when a
  different job has the same link. This applies when that job waits or
  runs, was delivered in the last 24 hours, or is in review with a file that
  can already be in Dalet.
- **Cut deliveries.** A delivery that stopped after the delivery record and
  before the confirmation, with no file in the watchfolder, goes to review
  (`DELIVERY_UNCONFIRMED`). The service never puts it back in the queue. MCR
  looks in Dalet for the file name. If the file is there, MCR clicks «Το
  έβαλα στο Dalet». If not, MCR clicks «Δοκιμή ξανά».
- **Staging files.** Each night at 04:15, the task `watchfolder_staging`
  removes the service's own unfinished `.<name>.mxf.tmp` files that are 10
  minutes old or more, from the top level of the watchfolder only.
- **Large mails.** One mail queues a maximum of 100 jobs automatically. The
  desk shows the links after the 100th as not downloaded, each with a button
  that queues it, and a note on the mail.
- **No second delivery after a crash.** The service records the file name
  before the final rename. After a restart, it does not deliver that video
  again.
- **A share that does not answer.** Finished videos wait on the server and go
  to the watchfolder when the share answers again.

### 5. System requirements

- Windows 10/11 or Windows Server 2019 or later, 64-bit (x64). An ARM64
  build is also available.
- Microsoft Edge or Google Chrome.
- Internet access for downloads and nightly updates.
- A minimum of 5 GB free disk space for new jobs. Plan for tens of GB.
- For mail: a Microsoft 365 mailbox and an Entra ID app registration with the
  Microsoft Graph application permission `Mail.Read` (or `Mail.ReadWrite`).
- Write access for the service account to the Dalet watchfolder share
  (`\\server\share`, not a mapped drive letter).

The release contains ffmpeg, ffprobe, bmxtranswrap, yt-dlp, Deno and the C++
runtime that they need. You do not install other software.

### 6. Install and upgrade

Refer to the [Administrator Guide](ADMIN_GUIDE.md):

- §2.1 Install with Setup, and §2.1b the first-setup wizard.
- §2.2 Upgrade. The settings, the database and the service account stay.
- §2.4 Unattended install, with its exit codes.

The daily work of MCR and the journalists is in the
[User Guide](USER_GUIDE.md).

### 7. Known limits

- **Inline video attachments.** A phone mail client can mark a video in the
  mail body as inline. The service possibly drops such a video, because it
  ignores inline attachments (for logos). This is not yet tested with real
  mail from iPhone or Outlook mobile. Ask journalists to attach videos as
  usual attachments.
- **Twin check of MCR re-runs.** For delivered jobs, the check looks back 24
  hours only. A link that was delivered more than 24 hours ago can be
  delivered again by «Δοκιμή ξανά» or «Νέα λήψη». The new file becomes
  `…_2.mxf` if the old file is still in the watchfolder.
- **Two services on one slow share.** If two service installations deliver
  to the same very slow share, the staging sweep has a race of some
  microseconds. No file is lost, but a delivery can be copied again.
- **Colour of web sources.** The service converts a web source with no colour
  tags as BT.601. It does not tone-map HDR or BT.2020 sources. A decision of
  the owner is pending.
- **Final check on the MCR machine.** Before unattended use, do a final check
  on the real MCR machine: the service account, the rights on the
  watchfolder share, and the restart actions of the service.

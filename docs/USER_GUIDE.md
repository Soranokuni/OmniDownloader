# OmniDownloader — User Guide

This guide is for the persons who use OmniDownloader every day: the **MCR
operators** at the desk and the **journalists** who send links. For
installation, configuration and maintenance, refer to the
[Administrator Guide](ADMIN_GUIDE.md).

The panels are in Greek. This guide quotes each label exactly as it shows on
the screen, in «» quotes, with its English meaning next to it. The glossary at
the end gives the fixed terms (§6).

---

## 1. What the system does

A journalist sends a mail with links to the ingest mailbox, or pastes a link
into the web panel. The links can go to social posts, news articles, YouTube
or attached files. OmniDownloader does these steps for each link:

1. It reads the mail and finds the journalist and the name of each story.
2. It finds the video on the page and downloads it.
3. It converts the video to the broadcast format of the station: XDCAM HD422
   1080i50 MXF, 8 audio tracks, −23 LUFS.
4. It checks the result.
5. It puts the file into the Dalet watchfolder, with a name such as
   `01A_PAPADAKI_FOTIA.mxf`.

If a check fails, the system does **not** deliver the file. The job then waits
on the MCR desk, and its card shows the reason.

**File names.** The name of a delivered file is
`NUMBER_JOURNALIST_KEYWORD.mxf`. These rules apply:

- The name has only capital Latin letters, digits and `_`.
- The name has a maximum of 60 characters before `.mxf`.
- The system writes Greek in Latin letters (Σεισμός → `SEISMOS`).
- Each other character, for example a dash or a space, becomes `_`
  (`PAPA-DAKI` → `PAPA_DAKI`, `fire in the hills` → `FIRE_IN_THE_HILLS`).
- If a name is too long, the system first removes letters from the end of the
  keyword. Then it removes letters from the end of the journalist's name.
- The story number has a minimum of two digits: 1 becomes `01`, 3A becomes
  `03A`. The number 12 stays `12`.
- The story number that you type has a maximum of 9 characters. Thus the A,
  B, C of the other videos of a story always stay in their names.
- If a file with the same name is already in the watchfolder, the new file
  gets `…_2.mxf`. The system never overwrites a file.
- If the mail gives no keyword for a link, the system reads the headline of
  the linked page. The keyword is the first word of the headline and the
  first name in it (Ρωσία … Ζαπορίζια → `ROSIAZAPORIZIA`). The system removes
  the name of the site and words such as «Δείτε βίντεο» first. If the system
  cannot read the page, the keyword comes from the link itself.
- When the language model is on, it gives a name to each video from the title
  and the text of its link and from the mail. A word of the journalist stays
  first in the name. The card shows the title of the link as one line below
  the name, when the name does not already say it.
- If the page did not answer then, the system tries again one time when the
  job starts: first the headline, then the title that yt-dlp gives. The card
  shows the new name, and the job history tells why ("Named from the page
  title"). The system does not change a name that you typed or changed. It
  does not change a video that is ready or in the watchfolder.

Each form (add a link, `/user`, rename) shows the name of the video while you
type.

**Day folders.** The administrator can set the system to put each file into a
subfolder for each journalist and day. This setting is usually off. When it
is on:

- The file goes into `<watchfolder>\<JOURNALIST>_<YYYY-MM-DD>\`, for example
  `PAPADAKI_2026-12-09\01A_PAPADAKI_FOTIA.mxf`.
- The videos of each mail go into their own mail folder in the day folder:
  `<NN>_<SUBJECT>\`, for example
  `PAPADAKI_2026-12-18\01_EPITHESI_STI_RIAZAN\01_PAPADAKI_RIAZAN.mxf`. NN is
  the number of the mail among the mails of that journalist on that day
  (`01`, `02`, …). SUBJECT is the subject of the mail in Latin letters,
  without `RE:` or `FW:`. A mail with one video also gets a mail folder.
- The date of a mail folder is the date the mail arrived. A video of that
  mail that is delivered after midnight also goes into that folder. A video
  with no mail uses the date of the delivery and goes directly into the day
  folder.
- A video with no journalist goes into `MCR_<YYYY-MM-DD>`.
- A second file with the same name gets `…_2.mxf` in the same folder.

You can delete an old day folder when you do not need its files. Do not
delete the folder of today while videos are delivered into it. If the system
cannot confirm a delivery, the job goes to «Χρειάζονται έλεγχο» (§4.10,
*"Check Dalet first"*).

For a normal mail, you do not do anything. Look at the desk when a job needs
a person.

---

## 2. Sign in and access for each role

Open the panel in a browser at the address that your administrator gave you
(for example `http://ingest-pc:8080`).

| Role | What you see | How you get access |
|---|---|---|
| **Journalist** (`user`) | `/user`: send links, see your own submissions | your own account (work mail address and password) |
| **MCR operator** (`open_mcr`) | `/mcr`: the full desk | an account, **or** no sign-in from an MCR desk on the newsroom network |
| **Administrator** (`admin`) | `/admin` and `/mcr` | an administrator account |

- After you sign in, the system opens the correct page for your role.
- The administrator gives a list of newsroom network PCs. These PCs open
  `/mcr` without a password. On all other PCs, each person must sign in.
- To change your password, use **«Αλλαγή κωδικού»** (Change password) at the
  top of the page. A new password has a minimum of 12 characters.
- To sign out, use **«Αποσύνδεση»** (Sign out).
- On `/user`, **«Αποσύνδεση από όλες τις συσκευές»** (Sign out of all
  devices) ends your sessions on all PCs and phones, also on this one. Use it
  if you signed in on a shared PC, or if you think that a different person
  uses your account. The page asks first. Then the sign-in page opens.

**NOTE:** If the database of the system does not answer, the page shows «Η
βάση δεδομένων δεν απαντά αυτή τη στιγμή· δοκιμάστε ξανά σε λίγο. Η σύνδεσή
σας δεν έληξε.» (The database does not answer now; try again soon. Your
session did not end.) You stay signed in. Try again after some seconds.

---

## 3. For journalists

### 3.1 Send links by mail (the usual procedure)

Write to the ingest mailbox as usual. A numbered rundown gives the best
result:

```
1. ΦΩΤΙΑ ΣΤΑ ΧΑΝΙΑ
https://www.example-news.gr/article/...

2. ΣΥΝΕΝΤΕΥΞΗ ΔΗΜΑΡΧΟΥ
https://youtu.be/...
https://x.com/.../status/...
```

- The number becomes the story number. The heading becomes the keyword.
- Two links under the same story become `2A` and `2B`.
- The system also downloads video attachments.
- The system ignores the links in your signature and the old links in quoted
  replies.
- The system removes the Microsoft "Safe Links" wrapper from a link.
- The system queues a maximum of 100 videos from one mail automatically. It
  always queues the attached videos. MCR sees the links after that point and
  can queue them one at a time. If you have more than 100 videos, send them
  in two or more mails.
- If you send the mail for a colleague on the roster, write «ΓΙΑ» and the
  surname of the colleague in the subject or in the text (for example «ΓΙΑ
  ΠΑΠΑΔΑΚΗ», or `GIA PAPADAKI` in Latin letters). The system then files the
  videos under that colleague. Use the surname, or the first name and the
  surname together. A first name alone is not sufficient: the mail then
  stays with you (§4.3).
- A direct link to an X (Twitter), Instagram or Facebook post with 2 to 10
  videos gives all the videos of the post: `1A`, `1B`, and so on. The system
  ignores the photos of the post. For Facebook, the post must be public: a
  person without an account must be able to see it.
- If a post contains only photos or a link, the system tells you that the post
  has no video. It does not take a video from the replies or from other posts.
- If you forward the same mail again, the system does not queue its videos
  again for the same journalist. It queues only the new links.

### 3.2 Send links from the web panel (`/user`)

The form is **«Αποστολή βίντεο»** (Send video):

| Field | Meaning |
|---|---|
| «Σύνδεσμος του βίντεο ή του άρθρου» | the link to the video or to the article |
| «Πολλοί σύνδεσμοι (ένας ανά γραμμή, έως 20)» | select it to paste a maximum of 20 links, one on each line; they become 1A, 1B, 1C… |
| «Λέξη-κλειδί του θέματος» | the story keyword (necessary) |
| «Αριθμός θέματος στο δελτίο» | the story number in the bulletin (default 1) |
| «Σημείωση για το MCR (προαιρετικά)» | a note for MCR (optional) |
| «Επείγον (μπαίνει πριν από τα άλλα)» | urgent: the job goes before the other jobs in the queue |

Below the list of links, the page counts them («N από 20 συνδέσμους»). If the
list has more than 20 links, the counter becomes red and the page does not
send the list. Then divide the list into two parts.

1. Push **«Αποστολή»** (Send).
2. Read the message. It is one of these:
   - «Στάλθηκε στο MCR ως `<name>`.mxf» — the job is in the queue with that
     file name.
   - «Στάλθηκαν N σύνδεσμοι στο MCR.» — the jobs for N links are in the queue.
   - «Ο σύνδεσμος υπάρχει ήδη στην ουρά.» — that link is already in the queue.

### 3.3 Monitor your submissions

**«Οι αποστολές μου»** (My submissions) shows what you sent and its state.
The list updates automatically. You do not refresh it.

- A bar shows the progress while the system works on a video.
- The bar does not show while the video waits for MCR (a check, an approval,
  a file-locker link).
- The step name shows, for example, «Ανάγνωση του βίντεο» (the system reads
  the downloaded video) and «Τελικός έλεγχος» (the final check before
  delivery).
- While a submission waits («Σε αναμονή»), you can withdraw it with
  **«Ακύρωση»** (Cancel). For 8 seconds, **«Αναίρεση»** (Undo) keeps it.

«Ειδοποίησέ με όταν ολοκληρωθεί ένα βίντεο μου» (tell me when a video of mine
is complete) saves your preference. The notification mail is not on yet at
each station. Ask MCR.

---

## 4. For MCR operators: the desk (`/mcr`)

### 4.1 The header

- **The health pill** — «Όλα καλά» (all is correct) in green, or «N
  προβλήματα» (N problems) in amber or red. Push it to see all the health
  lines of the system. The panel shows:
  - what is wrong and what to do;
  - the free space of the Dalet watchfolder and of the temporary folder;
  - the queue («N σε αναμονή · N σε εξέλιξη», N waiting · N in progress).

  To close the panel, push Escape or click a different area.

  The number on the pill counts the problems that «Προσοχή» shows (see
  below). It is red when a check is down. **«· Διαχ. N»** (Admin N) beside it
  counts the other problems of the administrator while their check is
  degraded. These problems are only in the panel of the pill.
- **«Προσοχή»** (Attention) — a card above the tabs, when there is a
  problem. It shows one line for each problem:
  - each check that is down, for all persons;
  - each problem that MCR solves;
  - each problem of the mail and of the browser, because videos do not
    arrive then.

  **«Τι κάνετε ▸»** (What to do) on a line shows the effect and the action.
  **«Προσοχή · N»** folds the card into one line. The card opens again by
  itself when a new problem comes, or when a problem becomes worse. A problem
  that stops the videos cannot be folded.
- **«🔔 Ήχος»** (Sound) — the sound settings: on or off, volume, the sounds
  that play, the reminder (§4.7).
- **«+ Προσθήκη συνδέσμου»** (Add link) — at the end of the tab row. It opens
  a panel on the right side. Use it to add a link manually (§4.6).
- **«Βοήθεια»** (Help) — next to it, a small menu:
  - **«Προδιαγραφές εκπομπής»**: the broadcast specification of each
    delivered file;
  - **«Συντομεύσεις πληκτρολογίου»**: the keyboard shortcuts;
  - **«Πίνακας τοίχου»**: the wall board (§4.11), in a new browser tab.
- **«Διαχείριση»** (Administration) — the admin page (administrators only).
- **«Καθυστερούν»** (Late) — a strip above the tabs. It shows only while a
  video is late (§4.9).

### 4.2 The tabs

| Tab | English | Contents |
|---|---|---|
| **«Εισερχόμενα»** | Inbox (opens first) | each mail and each link added manually, newest first |
| **«Σε εξέλιξη»** | In progress | jobs that wait or that the system processes |
| **«Χρειάζονται έλεγχο»** | Need checking | jobs that stopped and need a person, and videos that wait for approval |
| **«Ολοκληρωμένα»** | Completed | delivered jobs |

The number on each tab is the number of items in it. On «Χρειάζονται
έλεγχο», the number counts only the videos of today (§4.7). The older videos
that wait show beside it in grey as «+N παλαιότερα» (+N older). The tabs stay
at the top when you scroll. The «?» button on a tab tells what the tab shows.

The administration page
(«Διαχείριση») keeps the roster of journalists (names, addresses, aliases,
groups). The desk does not show the roster.

**Keyboard.**

| Key | Result |
|---|---|
| **J** / **K** | go to the next / previous card of the list on the screen (the mails, the cards of «Χρειάζονται έλεγχο», the videos of «Σε εξέλιξη») |
| arrow keys | the same as J / K, when a card has the focus |
| **Enter** | open the card («Περισσότερα», or the history of a held video) |
| **R** | «Δοκιμή ξανά» (Try again) |
| **A** | «Κατέβασμα» (Download) of the held video that has the focus; the desk asks first |
| **E** | «Απόρριψη» (Discard) of the mail that has the focus, on the «Εισερχόμενα» tab |
| **Z** | «Αναίρεση» (Undo) of the last action, on all tabs; push again for the action before it, while its «Αναίρεση» shows |
| **/** | go to the search field of the tab |
| **?** | show these shortcuts |
| **Esc** | close a window or a field |

In the window of a video (§4.4): **Space** plays or stops, **I** and **O** set
the start and the end of the piece, **←** / **→** move one frame, and
**Shift** + **←** / **→** move one second.

The keys do nothing while you type in a field, or while a window is open.
**E** and **Z** also do nothing while a menu is open. The letter keys also
work when the keyboard is set to Greek. There is no key for «Έγινε ingest»:
it moves files, thus it is always a click.

### 4.3 The «Εισερχόμενα» tab (the mails)

The filters are at the top. «Αρχειοθετημένα» and «Αγνοημένα» are under
**«Περισσότερα ▾»** (More):

| Filter | Shows |
|---|---|
| «Όλα» | all items |
| «Σε εξέλιξη» | mails with videos that the system still processes |
| «Θέλουν προσοχή» | mails with an item that needs you |
| «Ολοκληρώθηκαν» | mails with all videos delivered |
| «Χωρίς βίντεο» | mails with nothing to download |
| «Αρχειοθετημένα» | mails that a person or the nightly task archived (see *Discard and archive* below); they are not in «Όλα» |
| «Αγνοημένα» | mails that an ignore rule stopped (see *Ignored mail* below); they are not in «Όλα» |

**Today, by what each mail needs.** With the filter «Όλα» and no search, the
mails of today are in sections. An empty section does not show.

| Section | Contains |
|---|---|
| «Θέλουν εσάς» (They need you) | a video failed, needs a check, a manual download or an approval, or the system could not read the mail |
| «Ίσως ζητούν κάτι» (They possibly ask for something) | the system found no video, but the text speaks of video or archive material, or a link did not download |
| «Σε εξέλιξη» (In progress) | the videos wait or run |
| «Έτοιμα για ingest» (Ready for ingest) | the videos are delivered and wait for «Έγινε ingest» |
| «Τελείωσαν» (Finished) | nothing more to do; one closed line |
| «Χωρίς βίντεο» (No video) | nothing to download and nothing asked; one closed line |

- «Τίποτα δεν περιμένει εσάς.» (Nothing waits for you) shows when the first
  four sections are empty.
- Click «Τελείωσαν» or «Χωρίς βίντεο» to open the line. Click it again to
  close it. The line shows the number of mails and some of the senders.
- A mail that starts to need you leaves a closed line immediately.
- When you do «Δοκιμή ξανά» today on a video of an earlier day, its mail
  shows in the sections of today. Its time shows its day, for example
  «χθες 22:10».
- A filter other than «Όλα», or a search, shows one list with no sections.

**Earlier days.** Each earlier day is one line below today: the date, the
number of mails («N email») and the number that still need MCR («N θέλουν
προσοχή»).

- Click the line of a day to open it in place. Click it again to close it.
- An open day shows its mails with the newest first. Its mails with no video
  are in one closed line «Χωρίς βίντεο» at the end.
- The desk keeps the days that you opened while the browser tab stays open.
- A filter other than «Όλα», or a search, shows the matching days open.
- The day of the mail that you open is always open.
- The day changes at 00:00.

**The list holds still.** While the pointer or the keyboard focus is in the
list, no row moves. New mail waits in the line «↑ N νέα email · Εμφάνιση»
above the list. Click it to show the new mail. After 30 seconds, the new mail
comes in by itself. Urgent mail does not wait.

**A row.** Each mail is one row: the time, the sender with the journalist
below, the subject with the start of the text, the status, and the buttons. A
cyan dot before the sender shows a mail that you did not open. A mail with no
subject shows the start of its text. Click the row to open the mail.

Only the mails that need you have a coloured edge: amber — needs you; red —
failed; violet — waits for approval. Green words show a mail that is ready
for ingest. Each status also has its word and mark, for example «! 2 από 5
θέλουν έλεγχο» (2 of 5 need a check).

Each row has one button and the menu **«⋯»** (More), at the right:

- a mail that is not finished: **«Απόρριψη»** (see *Discard and archive*
  below);
- a mail that the system recommends to discard: **«Απόρριψη · δεν είναι
  βίντεο»** (Discard · it is not a video). The row shows the reason;
- a mail with delivered videos that are not yet marked: «Έγινε ingest (n)».
  It marks all of them (see the table of card buttons);
- a finished mail: «Αρχειοθέτηση». It has no menu.

**The «AI» line.** An open mail can show one sentence with the small tag «AI»
above its text. The language model wrote it: it tells what the journalist asks
for, for example only a piece of a video. It is information only. It changes
nothing by itself. Read the text of the mail before you act.

These labels can show on a mail:

- «χωρίς δημοσιογράφο» (no journalist) — the sender or the name is not in the
  roster. The files get a placeholder name. Ask the administrator to add the
  person or an alias.
- **«Να το θυμάμαι για αυτή τη διεύθυνση»** (Remember this for this address)
  — it shows on an open mail when you set the journalist and the sender's
  address is not in the roster. The desk asks first. After that, the mails
  from that address go to that journalist automatically. If the address
  belongs to a different journalist, the desk tells you. Only the
  administrator can change it.
- «δεν βρέθηκε βίντεο» — the system found no video in the mail.
- «μόνο φωτογραφίες» — the mail has only photos; there is nothing to
  download.
- «Δεν διαβάστηκε» — the system could not read the mail. Open it to make the
  system read it again.
- ««<όνομα>» ταιριάζει σε περισσότερους από έναν δημοσιογράφους: <persons>.
  Ελέγξτε ποιος είναι.» (The name matches more than one journalist: … Check
  who it is.) — two persons in the roster have this name, and the system
  could not decide. The note gives the persons. Check the journalist of the
  files, and set the correct one.

**How the system finds the journalist and the stories.** These rules help
you check a mail:

- A name in the subject («ΘΕΜΑΤΑ <όνομα>») has priority. If two persons in
  the roster have that first name, the system looks at the recipients in the
  forwarded header.
- A journalist can forward a mail that a different journalist of the roster
  wrote. The files then get the name of the person who wrote the mail. This
  applies only to a real forward: the subject starts with `Fw:` or `Πρ:`, or a
  forward header is at the top of the mail. The system finds the writer by
  the address or by the surname. A first name alone is not sufficient.
- «ΓΙΑ …» (for …) in the text of the sender, also in Latin letters (`GIA …`),
  files the videos under that colleague. This occurs only when exactly one
  person on the roster has that surname. The mail stays with the sender for a
  first name alone, a place name, «κ.» (Mr / Ms) with a name, or two possible
  persons. The open mail shows where the name came from, for example «από το
  κείμενο («ΓΙΑ …»)» (from the text).
- «εκ μέρους …» (on behalf of …) and «για λογαριασμό …» (for …) in the text
  have the same function as «ΓΙΑ …». «ΣΤΟ ΟΝΟΜΑ …» (in the name of …) has
  the same function in the subject and in the text. The text has priority.
- If the system cannot find the person of such a phrase («ΣΤΟ ΟΝΟΜΑ ΤΗΣ …»,
  «ΓΙΑ ΤΟΝ/ΤΗΝ …», «εκ μέρους …», «για λογαριασμό …») on the roster, and
  the LLM assist is on, the system asks the model. The system uses the answer
  only if it is a person on the roster and the phrase names that person. The
  videos then go to that person immediately, and the open mail shows the note
  of the LLM assist. If the model is off or does not answer, the mail stays
  with the sender.
- A mail that a person forwards again does not queue the same videos again
  for the same journalist. The new links in it go into the queue. A
  different journalist who sends the same video always gets a separate
  delivery (§4.4).
- A numbered list in the text of a story («1. … 2. …») is part of the story.
  It does not start new stories. An item with its own link is the exception.
- «ΓΙΑ ΠΛΑΝΑ: ΠΑΡΑΠΑΝΩ ΒΙΝΤΕΟ» points to the link above it.

The state of a video has the same word, colour and mark in all locations:
the badges of the desk, the small tags next to the links in the text of a
mail, the summary line of a mail and the `/user` page of the journalist.
**«Υπόμνημα»** (Key) on an open mail shows the key.

| Mark | Colour | State |
|---|---|---|
| ✓ | green | «Παραδόθηκε» (also «Παραδόθηκε χειροκίνητα») |
| ↻ | blue | «Σε εξέλιξη» |
| ◷ | grey | «Σε αναμονή» |
| ◉ | violet | «Για έγκριση» |
| ! | amber | «Χρειάζεται έλεγχο», «Χειροκίνητη λήψη» |
| ✕ | red | «Απέτυχε» |
| ⊘ | grey, dashed outline | «Ακυρώθηκε» |

**Open a mail** to see its text. Below «Βίντεο από αυτό το email · N», there
is one card for each video. Below the cards:

- **Offered videos** (cards «Προτείνεται: κι άλλο βίντεο στο ίδιο άρθρο») —
  other videos on the same page that the system did *not* take automatically
  (for example a promo clip of the site or a long show). **«Λήψη ως …»**
  (Download as …) downloads one with the name that shows.
- **«Σύνδεσμοι που δεν κατέβηκαν · N»** (Links not downloaded · N) — the
  links that the system did not download, each with the reason. **«Λήψη και
  αυτού ως N»** (Download this too as N) downloads one.
  - The system queues a maximum of 100 jobs from one mail automatically. The
    links after that point have the reason «Το email είχε πάνω από 100
    συνδέσμους: αυτός ήταν μετά τον 100ό και δεν μπήκε αυτόματα στην ουρά.».
    The mail also has the note «N σύνδεσμοι μετά τον 100ό δεν μπήκαν αυτόματα
    στην ουρά (όριο 100 ανά email). Βάλτε στην ουρά όσους χρειάζονται.». Queue
    only the links that the newsroom needs.
- **«Να διαβαστεί ξανά»** (Read again) — the system reads the mail again from
  the start (for example, after you corrected the roster).
- **«Εμφάνιση αφαιρεμένων (n)»** (Show removed) — shows the videos of this
  mail that a person removed (§4.4), in grey, with the tag «Αφαιρέθηκε».
  Each one has «Επαναφορά» (Restore). «Απόκρυψη αφαιρεμένων» hides them
  again.
- **«κανόνας…»** (rule…) — next to the sender of the mail. It opens the
  window «Αγνόηση των επόμενων email σαν αυτό» (Ignore the next mails like
  this one), which makes an ignore rule from this mail. See below.
- **«Τεχνικές λεπτομέρειες»** (Technical details) — the technical data, for
  support.

**Ignored mail («Αγνοημένα»).** Some mail never has a video for the news:
notices from a transfer service, newsletters, alerts. An ignore rule stops
such mail. The administrator controls the rules (Administrator Guide §6.4).

- An ignored mail makes no jobs, and the system does not keep its
  attachments. It shows only under the filter «Αγνοημένα». Its row and the open
  mail show «Αγνοήθηκε από τον κανόνα «<name>»».
- **«Επεξεργασία κανονικά»** (Process normally) — the system reads the mail
  as usual, with no rules, in a few seconds.
- You can also queue one link of the mail by hand, as for other links not
  downloaded. After that, the mail leaves «Αγνοημένα», and «Επεξεργασία
  κανονικά» is not possible: a normal reading can queue the same video a
  second time. Queue the other links that you need by hand.
- A built-in rule never ignores a mail from a journalist on the roster or
  from an address of the station. It never ignores a mail that makes a job,
  or a mail with links that wait for you. Links to the site of the service
  itself (for example Pinterest) are the exception.

**Make a rule: «Αγνόηση και των επόμενων».** Use this when the same type of
mail with no news video comes again and again.

1. Open the mail. Click **«κανόνας…»** next to the sender. You can also use
   **«Κανόνας για τα επόμενα…»** in the menu **«⋯»** of the row.
2. The window shows the sender of the mail. You cannot change it.
3. Tick **«Όλα τα email από το <domain>»** only if all mail from that domain
   has no news video.
4. Check the phrase in **«Το θέμα περιέχει (προαιρετικό)»**. The system
   proposes a phrase from the subject. You can also give a phrase in **«Το
   κείμενο περιέχει (προαιρετικό)»**, and a name in **«Όνομα του κανόνα»**.
5. Read the count below: «Ταιριάζει σε N email των τελευταίων D ημερών.» If
   it shows «Προσοχή: N από αυτά έφτιαξαν βίντεο.», the rule is too wide.
   Make the phrase more specific.
6. Click **«Αποθήκευση κανόνα»**.

**NOTE:** The rule applies only to new mail. The videos that exist do not
change.

The system refuses a rule that is not safe, and the window tells you why. For
example: a whole-domain rule for gmail.com or for the domain of the station,
a whole-domain rule with no phrase when more than one person sends from that
domain, or a phrase that is too general («βίντεο», a link).

**Discard and archive («Αρχειοθετημένα»).** An archived mail leaves the main
list. Nothing is deleted: the database keeps all mail and all jobs.

- **«Απόρριψη»** (Discard) — the button on the row of each mail that
  is not finished. One click is sufficient. No window opens. The key **E**
  does the same on the mail that has the focus.
  - It stops and hides each video of the mail that is not finished. It moves
    the mail to «Αρχειοθετημένα».
  - The videos that the system delivered stay in the watchfolder.
  - A video that the system delivers to Dalet at that time does not stop.
    The answer tells you this.
  - **«Αναίρεση»** (Undo) on the answer puts the mail back. The videos that
    waited or ran go back into the queue.
- **«⋯»** beside «Απόρριψη» opens a menu. Each line tells what it does:
  - **«Απόρριψη αυτού του email»** (Discard this mail) — the same as the
    button.
  - **«Απόρριψη και αγνόηση του <address>»** (Discard and ignore this
    address) — makes an ignore rule for the address of the sender, and
    discards the mail, in one click. The next mails from that address go to
    «Αγνοημένα».
  - **«Απόρριψη και αγνόηση όλου του <domain>»** (Discard and ignore the full
    domain) — the same, for each address that ends in @<domain>.
  - **«Κανόνας για τα επόμενα…»** (A rule for the next ones) — opens the rule
    window (see *Make a rule* above).
- The two lines «Απόρριψη και αγνόηση» show only on a mail with «χωρίς
  δημοσιογράφο». The system does not make this rule for a journalist of the
  roster or for an address of the station. For these senders, use the rule
  window.
- If the system refuses the rule (for example for a public mail provider), it
  discards nothing. It tells you the reason and opens the rule window.
- **«Αναίρεση»** on the answer puts the mail back and then removes the rule.
  If the rule ignored a mail in the meantime, that mail stays in
  «Αγνοημένα», and the answer tells you this. If the system cannot remove the
  rule, the answer tells you, and the administrator can delete it.
- On a mail with «Απόρριψη · δεν είναι βίντεο», the system is of the opinion
  that the mail is not a video request. The row shows why:
  - «μαζικό email» (bulk mail);
  - «έχετε απορρίψει κι άλλα από αυτόν» (you discarded other mail from this
    sender);
  - «κανένας σύνδεσμος δεν είχε βίντεο» (no link had a video);
  - «χωρίς σύνδεσμο ή βίντεο» (no link and no video).
- **«Απόρριψη N προτεινόμενων»** (Discard the N recommended mails) — on the
  line «Χωρίς βίντεο». One click discards the N mails that the system is sure
  about. It does not include the mail of the newsroom. The system examines
  each mail again. A mail that changed in the meantime stays, and the answer
  tells you («M έμειναν: άλλαξαν στο μεταξύ»). **«Αναίρεση»** puts them back.
- When you discard the same type of mail many times, one blue line shows above
  the sections: «Απορρίψατε N email από <name> και κανένα δεν είχε βίντεο. Να
  αγνοούνται από εδώ και πέρα;» (You discarded N mails from <name> and none
  had a video. Ignore them from now on?). No rule exists until you accept it.
  - **«Ναι, να αγνοούνται»** (Yes, ignore them) — makes the rule. «Αναίρεση»
    on the answer removes it.
  - **«Τι θα άλλαζε;»** (What would change?) — opens the rule window with the
    sender, the phrase and the count.
  - **«Όχι»** (No) — the line does not come back for 90 days.
- In «Αρχειοθετημένα», a mail that a person discarded shows the time and the
  person («Απορρίφθηκε 21:40 από …»), or the reason of the recommendation
  («Απορρίφθηκε 21:40 · πρόταση: μαζικό email»).
- **«Επαναφορά»** (Restore) — on an archived mail. It puts the mail back in
  the list, with exactly the videos that «Απόρριψη» stopped. These videos
  stay «Ακυρώθηκε» until you push «Δοκιμή ξανά» on their card.
- While a mail is archived, the system does not read it again, and you cannot
  queue a link from it. This also applies in /admin. Do «Επαναφορά» first.
- **«Αρχειοθέτηση όλων»** (Archive all) — on the line «Τελείωσαν». It moves
  the mails of that line to «Αρχειοθετημένα». The desk asks first.
- **«Καθαρισμός λίστας»** (Clean the list) — under **«Περισσότερα ▾»**, at the
  top of the tab. It moves each *finished* mail of all days to
  «Αρχειοθετημένα». It stops nothing and changes no video.
  - A mail is finished when each of its videos is delivered, cancelled,
    removed, or failed and cleared by MCR. A mail with no videos is also
    finished. The mail itself must have no failure and no links that wait
    past the limit of 100 videos.
  - A mail stays in the list if it has a video that waits, downloads, goes to
    Dalet, needs a check, or failed and is not cleared. A mail that failed, or
    that has links that wait past the limit, also stays.
- **Each night at 00:30** the system moves to «Αρχειοθετημένα» each finished
  mail with no activity since before today. Thus the main list shows today,
  and the mail that is not finished.

**Clean the list:**

1. Push **«Περισσότερα ▾»**, then **«Καθαρισμός λίστας»**.
2. The window shows the number of finished mails, and the number of mails
   that stay in the list because they are not finished.
3. Push **«Καθαρισμός λίστας»** in the window to confirm.
4. To put back the full batch, push **«Αναίρεση»** on the answer at the
   bottom of the page.
5. To find a mail later, open the filter «Αρχειοθετημένα». Push
   **«Επαναφορά»** on that mail.

**Mail of an earlier day.** The service reads mail only from today 00:00.
After an outage or a restart, it does not read mail that arrived before
00:00. If a person moves a mail of an earlier day out of Junk, the system
does not read it. Queue the links that the newsroom needs by hand (§4.6).

### 4.4 A job card

Each video has a card with its file name, its state and its current step:

> «Βήμα 4 από 7 · Μετατροπή στη μορφή εκπομπής»
> (step 4 of 7 · conversion to the broadcast format)

The seven steps are:

1. Find the video on the page.
2. Download.
3. Check the download.
4. Convert.
5. Wrap in MXF.
6. Check the broadcast specification.
7. Deliver to the Dalet watchfolder.

Before these steps, the video waits in the queue («Σε αναμονή»). After them,
the system archives the video («Αρχειοθέτηση») and the job is complete.

While a video waits, the card can show:

- «Σε αναμονή · Nο στη σειρά» — the video is number N in the queue.
- «Νέα προσπάθεια σε …» — an automatic retry after the given seconds or
  minutes. On the «Εισερχόμενα» tab, «(έγιναν N από M)» follows: the tries
  done and the maximum number of tries (§4.10).
- «Περιμένει τον φάκελο παράδοσης» — the video is ready and waits until the
  Dalet watchfolder answers (§4.10).

While the system processes the video, «· σε αυτό το βήμα N′» gives the
minutes on the current step. After 20 minutes, this text becomes amber. Its
tooltip is «Ασυνήθιστα πολλή ώρα στο ίδιο βήμα» (an unusually long time on the
same step).

**Refresh.** The desk refreshes the lists automatically every 5 seconds. These
rules apply:

- The desk draws a card, a list, the health banner or the health panel again
  only when its data changed. Thus the focus and a text selection stay.
- A link that you type into the field of a card stays, and the cursor stays
  at its position. Enter in that field does the same as the button next to
  it.
- If you cannot see the browser tab of the desk, the desk does not load the
  lists. When you show the tab again, the desk loads them immediately. The
  sounds, the «Καθυστερούν» strip and the pop-up messages continue.
- The desk also has a live connection for fast updates. If this connection
  stops, the desk opens it again after 5 seconds, then at intervals of a
  maximum of 30 seconds. The 5-second refresh continues during this time.

**States**

| On the card | Meaning |
|---|---|
| «Σε αναμονή» | the video waits in the queue |
| «Σε εξέλιξη» | the system processes the video |
| «Παραδόθηκε» | delivered to Dalet |
| «Παραδόθηκε χειροκίνητα» | you marked it as put into Dalet manually |
| «Χρειάζεται έλεγχο» | the job stopped; the card gives the reason |
| «Για έγκριση» | a repaired video that waits for your approval |
| «Χειροκίνητη λήψη» | a person must download it manually |
| «Απέτυχε» | the job failed after its retries |
| «Ακυρώθηκε» | cancelled |

**The same video for a different journalist.** «Ίδιο βίντεο με #N» (Same
video as #N) on a card tells you that the system queued the same link before,
for a different journalist (job #N). This is only information. The video gets
its own delivery, with its own name.

**Buttons.** The card shows only the buttons that apply to the state of the
job. The buttons of a video are in the same places on each tab:

1. **The next step**, in the colour of the state of the video: «Ολόκληρο ή
   κομμάτι…» (on a long video that waits for your selection), «Δοκιμή
   ξανά», «Ολοκληρώθηκε» (for example on a video for manual download) or
   «Έγινε ingest».
2. **Helpers**: «Άλλος σύνδεσμος…», «Άνοιγμα συνδέσμου» (Open link) and
   «Προεπισκόπηση» (Preview).
3. **At the right**: «Ολοκληρώθηκε» (when it is not the next step),
   «Επαναφορά» (on a removed video) and **«Περισσότερα ▾»** (More).

«Περισσότερα ▾» holds the other actions, always in this order: «Δοκιμή
ξανά», «Άλλο κομμάτι ή ολόκληρο…», «Μετονομασία…», «Νέα λήψη…», «Αναίρεση
ολοκλήρωσης» (Undo done),
«Αναίρεση ingest» (Undo ingest), «Ιστορικό», «Αρχειοθέτηση», «Ακύρωση»,
«Αφαίρεση». Each line has one line of explanation below it. «Ακύρωση» and
«Αφαίρεση» are red, after a line. The focus never starts on them. When the
column of the open mail is narrow, the helpers also move into this menu.

Colours: only «+ Προσθήκη συνδέσμου», and «Κατέβασμα» on a video that waits for
your approval, are filled cyan buttons. The next step
has the colour of the state. Red is only for an action that throws work
away («Αφαίρεση», «Ακύρωση»).

| Button | Result |
|---|---|
| «Δοκιμή ξανά» | try again: the job goes back into the queue |
| «Ολόκληρο ή κομμάτι…», «Άλλο κομμάτι ή ολόκληρο…» | on a long video: opens the window where you send the whole video or a piece (see *Long videos* below) |
| «Προεπισκόπηση» | opens the downloaded video in a window (see *Preview* below). It sends nothing |
| «Έγινε ingest» | on a delivered video: you put the file into Dalet. The system moves the file into the subfolder `Ingested` in its own folder (for example `PAPADAKI_2026-12-11\Ingested\`). It never replaces a file there: a name that is taken gets `_2`. The card stays as a blue line. «Αναίρεση» moves the file back if its old name is free. If the name is taken, or the watchfolder setting changed, the file and the mark stay, and a message tells you where the file is. If the file is open in another program, nothing changes: close it and push again. If the file is not in its folder, the system only sets the mark. Not for a video that you put into Dalet manually. When the administrator turned on the copy into Dalet, the button is «Ingest στο Dalet» (see below) |
| «Νέα λήψη…» | download again; if the file is already in Dalet, the new file is `…_2.mxf` (the system overwrites nothing) |
| «Μετονομασία…» | opens a field on the card: type the keyword (Greek or Latin) and the card shows the new file name; Enter saves, Escape closes |
| «Ακύρωση» | cancel immediately: the system does not send the video to Dalet. «Αναίρεση» for 8 seconds puts it back in the queue |
| «Ολοκληρώθηκε» | one button with two meanings; its tooltip tells you which. On a job that needs you («Χρειάζονται έλεγχο», «Για έγκριση»): you put the video into Dalet yourself, and the job closes as complete (the desk asks first; there is no «Αναίρεση»). On a job that waits, runs or was stopped: you finished this video yourself, or the system does not need to finish it. The job stops (also when it waits or runs). The system does not send a file to Dalet. The card stays in the list as a green line. «Αναίρεση» removes the mark: the job then shows «Ακυρώθηκε», and «Δοκιμή ξανά» runs it again. Not possible while the system delivers the file to Dalet, or after the delivery |
| «Αφαίρεση» | stops the job, also when it waits or runs, and removes the card from the lists. The job stays in the history. «Αναίρεση» for 8 seconds puts it back as it was: a job that waited or ran goes back into the queue. Not possible while the system delivers the file to Dalet, or after the delivery (use «Αφαίρεση παραδοθέντων από τη λίστα») |
| «Αρχειοθέτηση» | moves the card out of the list. It stops nothing and deletes nothing. Only for a job that does not wait or run: delivered, finished, stopped, failed, or one that needs a check. The card stays in its mail under «Εμφάνιση αρχειοθετημένων (n)»; «Επαναφορά» shows it again. When you archive the last card of a mail, the mail moves to «Αρχειοθετημένα» |
| «Επαναφορά» | on a removed video, under «Εμφάνιση αφαιρεμένων (n)» in its mail: shows the job again. A job that the removal stopped stays «Ακυρώθηκε»; «Δοκιμή ξανά» runs it |
| «Χρήση αυτού του συνδέσμου» («Χρήση» after «Άλλος σύνδεσμος…» on the «Εισερχόμενα» tab) | uses a link that you pasted instead of the link that the system found |
| «Ιστορικό» | on a card in «Χρειάζονται έλεγχο»: the history of the job, step by step, with «Αυτόματη επανάληψη» (§4.10). On the «Εισερχόμενα» tab, the history shows below a selected card |
| «Τώρα» | in the «Καθυστερούν» strip: try now, without a wait for the next retry (§4.9) |

**«Ingest στο Dalet» (experimental).** The administrator can set the system to
copy the file into Dalet for you. The button «Έγινε ingest» then changes to
«Ingest στο Dalet», and on a mail to «Ingest στο Dalet (n)». If you do not see
this name, the function is off and this part does not apply.

When you push the button:

1. The system copies the file into the folder of Dalet. The button shows
   «Αντιγράφεται στο Dalet…» (the copy is in progress). You can do other work.
2. When the copy is complete, the system moves the original into the subfolder
   `Ingested`. The card becomes a blue line.
3. A message tells you the result. If only some videos of a mail are complete,
   the message gives their number, and a different message gives the name of
   each other file and the reason.

**CAUTION:** Do not also drag the file into Dalet manually. Dalet then gets the
same video two times.

| What you see | What it means | What to do |
|---|---|---|
| «Αντιγράφεται στο Dalet…» | the copy is in progress | wait |
| a red reason on the card | the copy failed. The original did not move | read the reason. Push the button again, or tell the administrator if the reason tells you to |
| a yellow reason on the card: «Το βίντεο είναι στο Dalet…» | the video is in Dalet, but the original did not move | push the button again: the system only moves the original |
| «Νέα αντιγραφή στο Dalet;» | the system copied this file before, or it does not know if the copy arrived | look in Dalet first. If the video is there, push «Άκυρο». «Αντιγραφή ξανά» makes a second clip in Dalet |
| «Η ρύθμιση του ingest άλλαξε…» | the administrator changed the setting. The system did nothing | look at the new name of the button, then push it again |

«Αναίρεση» and «Αναίρεση ingest» move the original back into its folder. They
do not delete the copy: it stays in the folder of Dalet. If you do not want the
video there, remove it in Dalet.

**A hole in the source.** The history can show «Προσοχή: η πηγή έχει κενό 6.0
δευτ. στο 0:24 (χωρίς εικόνα και ήχο)» (Caution: the source has a hole). A part
of the source video is missing. The system delivers the video all the same.
Look at that point of the video before you put it on air. The system does not do
this check for a piece that you select, or for a video without sound.

**A source without sound.** The history can show «Προσοχή: η πηγή δεν έχει ήχο·
το αρχείο βγαίνει χωρίς ήχο» (Caution: the source has no sound; the file has no
sound). The system delivers the video all the same. Play the video on the page
of the source before you put the file on air. If you hear sound there, the file
is not complete: download the video manually.

**NOTE:** «Δοκιμή ξανά», «Νέα λήψη» and «Χρήση αυτού του συνδέσμου» do not
work when a different job has the same link and that job:

- waits in the queue or is in progress;
- was delivered in the last 24 hours; or
- is in «Χρειάζονται έλεγχο», and its file can already be in Dalet.

The desk then shows «Αυτός ο σύνδεσμος είναι ήδη η εργασία #N.», and the job
does not change. This prevents a second copy on air. Look at job #N first.

**Undo and confirmation.**

- These actions occur immediately, with **«Αναίρεση»** (Undo) for 8
  seconds: «Αφαίρεση», «Ακύρωση», «Απόκρυψη παλαιότερων από 3 ημέρες»,
  «Αφαίρεση παραδοθέντων από τη λίστα», and «Απόρριψη» of a mail.
- The answer shows where you clicked. The row or the card becomes one line:
  ✓, what occurred, «Αναίρεση» and a bar that shows the time. Nothing below
  it moves until the line closes.
- The time stops while the pointer or the focus is on the line, and while the
  browser tab is hidden.
- If the row is not on the screen (a different tab, filter or page, a closed
  day), or the action is for many items, the answer shows at the bottom
  centre. A maximum of three lines show there.
- The key **Z** does the «Αναίρεση» of the last action.
- These actions deliver a video or close a job permanently. The desk
  asks first, in a window on the page: «Κατέβασμα» (§4.5), «Ολοκληρώθηκε» (on
  a job that needs you), «Λάθος βίντεο», «Επόμενη επιλογή» and «Νέα λήψη…».
- The window opens with the focus on «Άκυρο» (Cancel). Escape also closes it.

**The «Χρειάζονται έλεγχο» tab is a work list.** It shows only the items that
wait for you. It sorts them by the action that you must do, not by date:

| Group | Do this first |
|---|---|
| «Για έγκριση» | watch the video and approve it (§4.5) |
| «Μεγάλα βίντεο: ολόκληρο ή κομμάτι;» | push «Ολόκληρο ή κομμάτι…» and select (see *Long videos* below) |
| «Χρειάζεται σύνδεση (cookies)» | paste a different link for the same video; if this occurs frequently with that site, ask the administrator for cookies |
| «Δεν βρέθηκε βίντεο» | paste the link to the video itself, or remove the card |
| «Χειροκίνητη λήψη» | download the file manually, put it into Dalet and push «Ολοκληρώθηκε» |
| «Άλλο» | usually «Δοκιμή ξανά»; the card tells you what to do |

At the top of «Χρειάζεται σύνδεση (cookies)», there is one card for each site.
It gives:

- the number of videos that wait for a sign-in there («3 βίντεο περιμένουν
  σύνδεση στο x.com»);
- the reason: the cookies of the site are missing, are expired, or do not
  sign in now;
- the action: the administrator uploads new cookies in «Διαχείριση» →
  Cookies.

The videos stay in the list below that card. When the cookies work, the
system tries the videos again automatically. You do not push a button.

Each card gives the reason for the wait in one sentence and shows one main
action. All other actions («Δοκιμή ξανά», «Ολοκληρώθηκε»,
«Μετονομασία…», «Αφαίρεση», «Ιστορικό», a different link) are under
**«Περισσότερα»** (More). The error code and the message of the tool are under
**«Τεχνικές λεπτομέρειες»**, for support.

**CAUTION:** If a delivery stopped before the end (`DELIVERY_UNCONFIRMED`),
the main action is «Ολοκληρώθηκε». Look in Dalet first. If you do not,
the video can go on air two times.

A video that the system will try again automatically is not in this list. It
is on «Σε εξέλιξη».

**Long videos: the whole or a piece.** The system does not send a video longer
than 30 minutes by itself (the administrator can change this limit). The video
waits in «Θέλουν προσοχή», in the group «Μεγάλα βίντεο: ολόκληρο ή κομμάτι;».
Its card shows the length. It is not an error.

1. Push **«Ολόκληρο ή κομμάτι…»**. A window opens with the video and a row of
   its frames. The system can need some time to prepare the picture. You can
   type the times before the picture comes.
2. Set the start («Από») and the end («Έως») of the piece. Use one of these
   methods:
   - drag the two handles on the row of frames;
   - go to the correct frame and push «Εδώ» (Here), or the key **I** or **O**;
   - type the time: `12:30` (minutes and seconds), `1:02:03`, or with frames
     `1:02:03:04`;
   - click a time next to «Από το mail:». The system found these times in the
     mail. It does not apply them by itself.
3. Push «Αναπαραγωγή του κομματιού» to watch only the piece.
4. Push **«Στείλτε το κομμάτι»**. The button shows the length of the piece. To
   send all of the video, push **«Ολόκληρο το βίντεο»**.

- The job goes back into the queue. The system makes and delivers the video.
  The card of a piece shows «Κομμάτι 12:30 – 15:45».
- For a video longer than 3 hours, you can send only a piece. The maximum
  length of a piece is 3 hours. The minimum length is 1 second.
- If you close the window, your marks stay until you load the page again. A
  click outside the window does not close it while a piece is marked.
- If a different person selects first, the window tells you and closes.
- The system keeps the downloaded video for 3 days. After that, the window
  shows «Το αρχείο δεν υπάρχει πια στον δίσκο». You can type the times. The
  system downloads the video again when you send.
- If the job stops after your selection, or you cancel it, use «Περισσότερα ▾»
  → «Άλλο κομμάτι ή ολόκληρο…» to select again.

**Preview.** «Προεπισκόπηση» opens the downloaded video in the same window. You
see it as it came from the site, before the conversion. The button shows only
while the system keeps the file. ⤢ at the top makes the window larger. This
window sends nothing and changes nothing.

### 4.5 Approvals

When the normal procedure fails on a news page, the system can find the video
with a different procedure (the "repair" procedure). It also can find the video
in a player that it does not know. When the system is not sure that the video is
correct, it does not deliver the video. The video waits for you («Για έγκριση»).

You can decide in two places. The buttons are the same.

- **In the mail, on the «Εισερχόμενα» tab.** Open the mail. The card of the
  video gives the reason for the wait, for example «Δεν έχει ήχο» (It has no
  sound).
  1. Push **«Προεπισκόπηση»** (Preview), or click the card. The video and a sheet
     of its frames open on the card. Click a frame to go to it. Only one
     preview is open at a time.
  2. Push «Κατέβασμα» or «Λάθος βίντεο».
  3. For more data, push the mark «Για έγκριση» or «Όλα τα στοιχεία» (All the
     data). The full card opens.
- **On the «Χρειάζονται έλεγχο» tab, under «Για έγκριση».** The full card also
  shows the picture of the article, the checks and the other buttons.

The buttons:

- **«Κατέβασμα»** (Download) — it is the correct video. The system puts the file
  into the delivery folder. If the preview is open in the mail, the desk does not
  ask. In all other cases, the desk asks first.
- **«Λάθος βίντεο»** (Wrong video) — it is the incorrect video. The desk asks
  first. Then the system deletes the file, and the job goes to «Χρειάζονται
  έλεγχο».
- **«Απόρριψη…»** (Reject…), only on the full card — you do not want the video
  for a different reason. Give a short reason and push **«Απόρριψη»** to confirm.
  The system uses the reason to learn what not to select again.

When you approve a video from a player that the system does not know, the next
videos from the same player do not wait. When you reject it, they wait again.

**A video from a new player, delivered without approval.** When the checks show
that the video is correct, the system can deliver it by itself. The card then
shows «Κατέβηκε μόνο του από νέο player (…)» (It downloaded by itself from a new
player) and the button **«Λάθος βίντεο»**. In the mail, click the line of the
video to see them. The mark goes away when you push «Έγινε ingest». If the video is
incorrect, push «Λάθος βίντεο»: the next videos from that player wait for you.
The card then shows «Λάθος βίντεο: μην το περάσετε» (Wrong video: do not use
it), so that your colleagues see it too.

**Exception: a trusted recipe.** MCR approved a recipe five times on a site
and never rejected it there. That recipe can then deliver automatically. Its
card is not under «Για έγκριση». It is with the delivered videos and has the
mark «Αυτόματη παράδοση — έμπιστη συνταγή (N εγκρίσεις)».

If that video is the incorrect video, push **«Λάθος βίντεο»** (Wrong video) on
the card. The result:

- The recipe loses its trust on that site immediately. Its next videos wait
  for you again.
- A rejection of a video of that recipe on that site also ends its trust. This
  applies to «Λάθος βίντεο», «Δεν είναι αξιοποιήσιμο» and «Άλλο».
  «Επόμενη επιλογή» (Next choice) always waits for you.
- A new download of the job removes the button. Its video then waits for your
  approval again.
- A second push of the button does nothing more.

**CAUTION:** The file is in the delivery folder. «Λάθος βίντεο» never touches it.
Delete the file from the folder yourself. If you put the video into Dalet, remove
it from Dalet also. This applies to a video from a new player and to a trusted
recipe.

### 4.6 Add a link manually

1. Push **«+ Προσθήκη συνδέσμου»** at the end of the tab row. A panel opens on
   the right side, next to your list.
2. Type the link, the surname of the journalist, the keyword and the story
   number.
3. For an article with more than one video, set «Από άρθρο: μόνο τα πρώτα …
   βίντεο» (only the first N videos).
4. To put the job first in the queue, select **«Επείγον»** (Urgent).
5. Push **«Προσθήκη στην ουρά»** (Add to queue). The panel closes and
   «Σε εξέλιξη» opens.

To close the panel without a new job, push Esc or «✕».

### 4.7 Sounds and pop-up messages

When all the videos of a mail are complete, the desk plays a short chime. A
rising chime means that all videos are delivered. A falling chime means that
the mail is complete but an item needs you. The falling chime plays only for
a mail of today (see *Today's videos* below). The desk also shows a pop-up
message «✔ Email «…»» or «⚠ …».

**NOTE:** After you open the desk, click one time in the page. If you do not,
the browser keeps the sound off.

The desk also tells you when the ingest service stops its answers («Η
υπηρεσία λήψης δεν απαντά», The ingest service does not answer) and when it
answers again («Η υπηρεσία λήψης απαντά ξανά»).

**«🔔 Ήχος»** in the header opens «Ρυθμίσεις ήχου» (Sound settings):

- sound on or off («Ήχος ανοιχτός»);
- the volume («Ένταση»);
- for each of the four sounds, a switch and a «Δοκιμή» (Test) button:
  1. all the videos of a mail are delivered (rising);
  2. an item needs you: a review or a late video (falling);
  3. a problem with the health of the system or the service (three low
     notes);
  4. a video waits for approval (two notes, up).
- **«Υπενθύμιση»** (Reminder): it plays again every N minutes while a video
  waited for you for more than N minutes. N is 10 by default; you can set 1
  to 120. It also shows a message that tells how many videos wait for you,
  and for how long. A video that you hid from the review list does not count.

**Today's videos.** The sound for an item that needs you and the reminder
count only today's videos:

- a video that the system made today, or that MCR tried again today;
- between 00:00 and 02:00, also a video made in the last two hours.

Older videos that wait do not make a sound. They stay in the lists and in the
line of their day. The numbers of the tab «Χρειάζονται έλεγχο» (videos) and
of the filter «Θέλουν προσοχή» (mails) count only today's items. The older
items show beside the number as a grey «+N παλαιότερα». A video that you hid,
removed or archived never makes a sound.

**NOTE:** A video from the day before does not ring or remind if its
automatic retries end more than two hours after the system made it. It counts
in «+N παλαιότερα» and shows in the line of its day.

**NOTE:** Between 00:00 and 02:00, a video from the evening before can leave
the two-hour margin in the same 5 seconds in which a new video fails. The
sound for the new video then does not play. The reminder tells you about it.

The settings apply only to this computer and this browser. Thus a wall screen
can stay silent while the screen of the operator plays sounds. The pop-up
messages always show, with or without sound.

While a video waits for approval, the desk gives a reminder 15
minutes after the oldest video was held, and then every 30 minutes: «N βίντεο
περιμένουν έγκριση». The sound is «Ένα βίντεο περιμένει έγκριση». It uses the
same settings: if «Υπενθύμιση» is off, there is no reminder; if that sound is
off, there is no sound. The approval time of a held video counts only while a
desk has its live connection open. The wall board does not count.

**Messages.** The messages of the desk show at the bottom right. They do not
cover the filters and the first mails of the list. There are three types:

- **News** — an amber line about something that the desk saw by itself: a
  video that needs you, a health problem, a mail with failures, the reminder.
  It has **«Προβολή»** (View) to go to the item, and «✕». It goes away by
  itself after 15 seconds. The time stops while the pointer or the focus is on
  it. A maximum of two show. A newer line about the same item replaces the
  older line. A list that did not load shows one amber line until the list
  loads again.
- **A red message** (an error) — only for an action of yours that failed. It
  stays until you close it with «✕». The desk shows a maximum of three; the
  oldest goes first.
- **Other messages** — they close automatically after 6 seconds.

The desk gives a health problem in three parts, in «Προσοχή» above the tabs
and in the panel of the health pill:

1. what occurred;
2. the effect on the videos («Για τα βίντεο: …»);
3. the action («Τι κάνετε: …»), and who does it: **MCR** or
   **Διαχειριστής** (the administrator).

A sentence names a site that stopped giving video, for example «Ο ιστότοπος
example.gr δεν δίνει βίντεο από τις 14:21 (4 αποτυχίες στη σειρά).» The
technical text of the system is only in the panel, under «Τεχνικές
λεπτομέρειες», for support.

### 4.8 Keep the lists short

- «Αφαίρεση παραδοθέντων από τη λίστα» (Remove delivered from the list), on
  the «Σε εξέλιξη» tab, removes the delivered videos from that list. They
  stay in «Ολοκληρωμένα».
- In «Χρειάζονται έλεγχο», you can filter by journalist and search for a file
  name, a word or a link. «Απόκρυψη παλαιότερων από 3 ημέρες» hides items
  older than 3 days. «Εμφάνιση κρυμμένων (N)» shows them again.
- In «Ολοκληρωμένα», you can filter by journalist and by group («Χωρίς ομάδα»
  for the items with no group). You can also search for a file name, a word
  or a link.

### 4.9 Late videos («Καθυστερούν»)

The strip **«Καθυστερούν»** (Late) is above the tabs, on all tabs. It shows the
videos that still wait or are in progress 10 minutes after they arrived (5
minutes for an urgent video). If you pushed «Δοκιμή ξανά», the time starts at
that push. The administrator can change these minutes. The strip shows the
five oldest videos, then «και άλλα N» (and N more). When no video is late,
the strip goes away.

Each row has the file name, «Επείγον» for an urgent video, the reason, and
«πριν από N′» (the minutes since the video arrived). The reasons:

| Reason | Meaning |
|---|---|
| «Περιμένει τον φάκελο παράδοσης» | the video is ready, but the Dalet watchfolder does not answer; the system delivers it automatically when the watchfolder answers (§4.10) |
| «Νέα προσπάθεια στις HH:MM · …» | an automatic retry at that time, then the reason in Greek |
| «Ζωντανή μετάδοση· επόμενος έλεγχος HH:MM» | the link is still a live broadcast; the system checks it again at that time. This row shows at all ages |
| «Σε εξέλιξη · στο τρέχον βήμα εδώ και N′» | in progress, N minutes on its current step |
| «Σε αναμονή στη σειρά» | the video waits for its turn in the queue |

**«Τώρα»** (Now) shows on a retry row or a live-broadcast row. It makes the
system try immediately, without a wait for the time on the row. Use it when
you know that the cause is gone. The button does not show for a video that
waits for the watchfolder. «Τώρα» counts as your action on the job (§4.10,
second chance). It does not start the 2-hour limit again.

When a video becomes late, the desk plays the short falling chime one time.
It shows «Ένα βίντεο καθυστερεί» or «N βίντεο καθυστερούν». A late video does
not need you yet: the system continues to try. The desk does not count it
with the videos that need a check.

### 4.10 Automatic actions of the system

**Retries.** When a video fails for a reason that usually goes away, the job
tries again automatically. The reason sets the intervals:

| Reason | Tries again after |
|---|---|
| a network problem or a time-out | 30 s, 2, 5 and 10 minutes |
| the source refused (HTTP 403) | 30 s and 2 minutes |
| the platform limits downloads for a time (YouTube "confirm you're not a bot", "try again later") | 2, 5, 10 and 15 minutes |
| a live broadcast, or a premiere that did not start | checks 10, 30, 60 and 120 minutes after the first try found it live |
| the disk is full | 10 minutes, three times |

The system does not retry a job automatically after 2 hours. The 2 hours
start when the job arrived, or at your last «Δοκιμή ξανά». When the retries
end, the job goes to «Χρειάζονται έλεγχο» and its card tells you. Examples:

- «Δεν τα κατάφερε μετά από 5 προσπάθειες. Πατήστε «Δοκιμή ξανά» ή
  επικολλήστε άλλον σύνδεσμο.»
- For a broadcast that stayed live: «Η μετάδοση ήταν ακόμη ζωντανή (ή δεν είχε
  ξεκινήσει) σε όλους τους αυτόματους ελέγχους. …»

**One platform at a time.** These video platforms get one download at a time:
YouTube, X, Facebook, Instagram, TikTok, Vimeo, Dailymotion, Streamable. The
links start one after the other, some seconds apart. Thus a mail with many
YouTube links does not start the bot check of the platform. Such a video can
start a little later; this is normal. If the platform refuses, no new
download starts there for 2 minutes. The card then shows «Ο ιστότοπος
περιορίζει προσωρινά τις λήψεις. Γίνεται αυτόματη επανάληψη.» If the retries
end, the card adds advice about the cookies of the site. Tell the
administrator.

**The watchfolder does not answer.** A complete video that the system cannot
write into the Dalet watchfolder waits on the ingest server. Its card shows
«Περιμένει τον φάκελο παράδοσης». When the watchfolder answers again, the
system delivers the video automatically, one time. This applies for all
periods of time. You do not do anything. You cannot rename the video while it
waits. The desk also shows «Πρόβλημα: Watchfolder — …».

**"Check Dalet first".** A delivery can stop before the end (a restart, a
crash, or an error during the copy). If the system cannot confirm that the
file arrived, the job goes to «Χρειάζονται έλεγχο» with the code
`DELIVERY_UNCONFIRMED` and the text «Η παράδοση διακόπηκε και δεν είναι
βέβαιο αν το αρχείο έφτασε. …». The system never starts such a job again by
itself, because Dalet can have the file already. Only you can do the check.

**CAUTION:** A retry without a check in Dalet can put a second copy
(`…_2.mxf`) on air. Do the check first.

1. Get the file name of the job from the card or from «Ιστορικό» (for example
   `03_PAPADAKI_FOTIA.mxf`).
2. Look for that file name in Dalet.
3. If the video is in Dalet, push «Ολοκληρώθηκε».
4. If the video is not in Dalet, push «Δοκιμή ξανά».

**Second chance.** A job in «Χρειάζονται έλεγχο» goes back to the queue
automatically when its cause is repaired. This occurs one time for each
cause:

- the administrator added or tested cookies for its site (a job that needed a
  sign-in, or that the platform continued to limit);
- a new yt-dlp (or Deno) was installed and passed its check (a job where the
  system did not find or could not get the video);
- a news site that stopped giving video works again (the jobs of that site
  where the system did not find the video).

Its history then shows «Αυτόματη επανάληψη: …» and the reason, for example
«Αυτόματη επανάληψη: νέα cookies για x.com». These limits apply:

- It occurs only in the 2 hours after the job arrived (or after your last
  «Δοκιμή ξανά»).
- It occurs a maximum of three times for one job.
- It never occurs on a job that a person acted on. These actions stop it:
  «Δοκιμή ξανά», «Τώρα», «Μετονομασία…», «Ακύρωση», «Νέα λήψη»,
  «Ολοκληρώθηκε», «Αρχειοθέτηση», a rejection, «Λάθος βίντεο», or an offered video put in the queue.
  After such an action, the job waits for a person.
- It does not occur when the same link is already in the queue or was
  delivered in the meantime.
- It does not occur when the video of the job can already be in Dalet.

### 4.11 The wall board (`/board`)

`/board` is a page for a monitor on the wall of the control room, in large
letters. It only shows data; it changes nothing.

- **«Περιμένουν εσάς»** (Waiting for you) — three numbers: the videos that
  need a check, the videos that wait for approval (with the time of
  the oldest), and the late videos. A number that is not zero is amber. If
  the system could not count a number, the board shows it blank, never as 0.
- **«Σε εξέλιξη τώρα»** (In progress now) — each video in progress, with its
  step and its progress, and the number of videos in the queue.
- **«Υγεία του συστήματος»** (System health) — «Όλα καλά», or each problem
  with the same words as on the desk.

The board refreshes every 5 seconds and shows the time. If the service does
not answer in 15 seconds, or answers with a server error, a red line shows
«Η υπηρεσία λήψης δεν απαντά». The persons who can open the desk can also open the board. On the wall
screen, sign in one time with an MCR account, or use a PC on the MCR network.

### 4.12 The tray icon on the server

On the ingest server, a small icon next to the clock shows the state of the
service. The icon starts when you sign in on the server.

| Dot | Meaning |
|---|---|
| green | The service runs. |
| grey | The service is stopped. No mail is read and no video is delivered. |
| amber | The service starts or stops, or the icon cannot read the state. |

Click the icon (left or right button) to open its menu:

- «Άνοιγμα MCR» — opens the desk.
- «Άνοιγμα Admin» — opens the admin page (administrators only).
- «Εκκίνηση υπηρεσίας» — starts the service.
- «Διακοπή υπηρεσίας» — stops the service. The icon asks first.
- «Επανεκκίνηση υπηρεσίας» — stops and starts the service. The stop waits
  for the deliveries in progress.
- «Κλείσιμο εικονιδίου» — closes the icon. The service continues.

**CAUTION:** «Διακοπή υπηρεσίας» stops all ingest. While the service is
stopped, no video goes to Dalet. Stop the service only for a known reason.
If the dot is grey and you did not stop the service, click
«Εκκίνηση υπηρεσίας» and tell the administrator.

---

## 5. Usual reasons for a stopped job, and the action

The card always gives the reason in Greek. The usual reasons:

| Reason | Action |
|---|---|
| Sign-in necessary (for example X, Instagram, Facebook) | the site needs the cookies of the station: tell the administrator (Admin → Cookies). When the cookies are added, a job younger than 2 hours that no person touched goes back to the queue automatically (§4.10). If not, push «Δοκιμή ξανά». |
| No video on the page | open the link yourself. If there is a video, paste its direct link with «Χρήση αυτού του συνδέσμου», or download it manually and push «Ολοκληρώθηκε». |
| «Το βίντεο του άρθρου είναι σε player που δεν διαβάστηκε αυτόματα…» | the video of the article is in a player that the system could not read (for example a Connatix player on Gazzetta). The system delivered nothing, thus no wrong video goes to Dalet. Open the link and check the video. Push «Δοκιμή ξανά» to read the page again. If it fails again, do the action for «No video on the page». |
| «Φωτογραφία» (Photo, blue-grey ▣ badge) | the link went to a photo, not to a video. MCR does not take photos, thus the job closes automatically. It does not count in «Θέλουν προσοχή». Known image servers (Google thumbnails, OpenAI images, Pinterest, Twitter media) make no job; the «Εισερχόμενα» tab shows them as «Φωτογραφία». If the journalist wanted a video, ask for the link to the video. |
| Live broadcast | the system checks it again automatically for 2 hours (§4.10). If it stays live, ask the journalist for the clip, or push «Δοκιμή ξανά» when the recording is available. |
| Video removed or private | ask the journalist for a different source. |
| Network problem or time-out | the system tries again automatically (§4.10). When the card says that the tries stopped, push «Δοκιμή ξανά» or paste a different link. |
| «Ο ιστότοπος περιορίζει προσωρινά τις λήψεις» (YouTube "confirm you're not a bot", "try again later") | the system tries again automatically for approximately 30 minutes. If it stops, push «Δοκιμή ξανά» later. If it occurs frequently, tell the administrator (cookies for that site). |
| «Περιμένει τον φάκελο παράδοσης» | no action: the system delivers the video when the watchfolder answers (§4.10). If the wait is long, tell the administrator. |
| «Η παράδοση διακόπηκε και δεν είναι βέβαιο αν το αρχείο έφτασε…» | **CAUTION:** look in Dalet first. If the video is there, push «Ολοκληρώθηκε». If it is not there, push «Δοκιμή ξανά» (§4.10). |
| Failed the broadcast check | the system did *not* deliver the file. Push «Δοκιμή ξανά» one time. If it fails again, send the «Τεχνικές λεπτομέρειες» to support. |
| «Απέτυχε η μετατροπή…» (the conversion failed) | the system already tried a second method one time. This also occurs when the system cannot measure the loudness of the sound. The system never sends a video with unmeasured loudness to Dalet. Push «Δοκιμή ξανά» one time. If it fails again, tell the administrator. |
| «Διάρκεια … Διαλέξτε ολόκληρο ή κομμάτι.» | it is a long video, not an error. Push «Ολόκληρο ή κομμάτι…» and send the whole video or a piece (§4.4). |
| «Το βίντεο διαρκεί πάνω από 3 ώρες…» | the system does not send a video longer than 3 hours, and the administrator set the question for long videos off. «Δοκιμή ξανά» does not help. Ask the journalist for the video in parts that are shorter than 3 hours. |
| File locker (WeTransfer, MyAirBridge, TransferNow, SwissTransfer, Filemail, FEX, MEGA, kDrive, or a shared folder) | download the file manually, then push «Ολοκληρώθηκε». See the notes below this table. |
| An attached video that did not download | if the card gives the time of the next try, wait: the system tries again by itself. If the card names another job, do nothing here and push «Αφαίρεση». If not, open the mail, save the attachment, put it into Dalet and push «Ολοκληρώθηκε». |
| «Σύνδεσμος σε άγνωστο site από αποστολέα εκτός σύνταξης» (on the «Εισερχόμενα» tab, no card) | a mail from a sender outside the newsroom (not the address or domain of a colleague) does not open links to sites that the system does not know. Newsletters and spam have many tracking links. YouTube, social video, known news sites and file lockers from such senders work as usual. If you need the link, push «Λήψη και αυτού» next to it. This does not apply to the mail of a colleague. |

**File lockers, notes:**

- If the administrator set the browser capture on, the system first tries the
  page one time. If that fails, the card names the service and the reason.
- A link to one file on Dropbox, Google Drive, OneDrive or SharePoint
  downloads automatically, as each video does. Two exceptions: the
  administrator set this off (the card then tells you), or the file is larger
  than the size limit.
- Only the link to the files becomes a card. The help, terms, account and
  "report" pages of the service do not.
- A notice from the service about files that **we** sent (sent, downloaded,
  expiring, link created) puts nothing in the queue. The «Εισερχόμενα» tab
  gives the reason.
- The system never opens links that do an action (unsubscribe, delete a
  transfer, report abuse).
- A mail from an unknown service that has a file link gets a warning on the
  «Εισερχόμενα» tab. Check it. If you need the link, add it to the queue
  manually.

The system never overwrites a file in the Dalet watchfolder. A file shows
there only when it is complete.

---

## 6. Glossary

| English | Ελληνικά | Meaning |
|---|---|---|
| administrator | διαχειριστής | the person who installs and configures the system (role `admin`) |
| approval | έγκριση | the decision of MCR that a held video is correct («Κατέβασμα») |
| card | κάρτα | one job on the desk |
| cookies | cookies | the sign-in data of the station for a site |
| day folder | υποφάκελος ημέρας | a subfolder `<JOURNALIST>_<YYYY-MM-DD>` in the watchfolder (§1) |
| mail folder | υποφάκελος email | a subfolder `<NN>_<SUBJECT>` of one mail in a day folder (§1) |
| delivery | παράδοση | the copy of a complete file into the watchfolder |
| desk | γραφείο ελέγχου | the MCR page `/mcr` |
| file locker | υπηρεσία αποστολής αρχείων | a file transfer site (WeTransfer, MEGA, …) |
| health pill | ένδειξη υγείας | the health indicator in the header |
| held video | βίντεο για έγκριση | a repaired video that waits for approval («Για έγκριση») |
| ingest service | υπηρεσία λήψης | the Windows service that does all the work |
| job | εργασία | the work of the system for one link or attached file; it makes one video file |
| journalist | δημοσιογράφος | the person who sends links (role `user`) |
| keyword | λέξη-κλειδί | the story name in the file name |
| late | καθυστερεί | a video that still waits or is in progress after the set minutes («Καθυστερούν») |
| link | σύνδεσμος | a web address |
| mail | email | a message to the ingest mailbox |
| offered video | προτεινόμενο βίντεο | a video on the same page that the system did not take automatically |
| queue | ουρά | the jobs that wait for their turn |
| recipe | συνταγή | a procedure of the repair route for one site |
| retry | επανάληψη | one more try of a job |
| loudness | ένταση ήχου | the level of the sound; the system corrects it to −23 LUFS |
| review | έλεγχος | the work list «Χρειάζονται έλεγχο» |
| roster | κατάλογος δημοσιογράφων | the list of journalists, addresses and aliases |
| step | βήμα | one of the seven stages of a job |
| story number | αριθμός θέματος | the number of the story in the bulletin |
| tab | καρτέλα | one of the four lists of the desk |
| tray icon | εικονίδιο ειδοποιήσεων | the icon of the service next to the clock of the server (§4.12) |
| wall board | πίνακας τοίχου | the page `/board` |
| watchfolder | watchfolder | the Dalet folder for delivered files (the screen says «φάκελος παράδοσης») |

OmniDownloader - installation
=============================

INSTALL WITH SETUP (new PC; the usual procedure)
  1. Copy OmniIngest-Setup-<version>-<date>-<arch>.exe to the PC. It is next
     to this zip.
     <arch> is x64 or arm64. A 64-bit Intel/AMD server needs the x64 files.
     The name of this folder also ends with its <arch>.
  2. Check the file. In PowerShell, type:
       (Get-FileHash .\OmniIngest-Setup-<version>-<date>-<arch>.exe).Hash
     The result must be the same as the first word of
     OmniIngest-Setup-<version>-<date>-<arch>.exe.sha256 (upper or lower case
     is not important). If it is not the same, do not run the file: copy it
     again.
  3. Double-click the file.
     NOTE: The file is not code-signed. On the first run, Windows can show
     "Windows protected your PC". Click "More info", then "Run anyway".
  4. When Windows asks for administrator rights, click "Yes".
     The pages are in Greek when the Windows display language is Greek, and
     in English for all other languages (/lang el or /lang en selects one).
  5. On each page, answer the question:
       - The folder: click "Install" (C:\OmniIngest), or first click
         "Change folder..." to select a different folder.
       - The account of the service: select "The built-in service account
         (recommended)" for a watchfolder on this computer, or on a share that
         accepts the account of this computer. Select "A Windows account..."
         for a NAS or for a share that asks for a user name. Windows then asks
         for its password.
       - The summary: read it, then click "Install".
  6. Setup installs and starts the service. Then it shows
     "OmniIngest is installed."
  7. Click "Close". The admin page opens in your browser on this computer.
  8. Sign in as Admin / Admin. This is the first-run account. It works only
     from this computer. The setup wizard continues there (refer to
     "INSTALL FROM THIS FOLDER", step 4).
     NOTE: If the folder has the database of an earlier installation (an
     uninstall that kept the data), there is no first-run account. Sign in
     with the administrator of that installation, as the last page says.

  If Setup says "Setup cannot continue", Setup did not change anything. The
  reason and the action are in docs\ADMIN_GUIDE.md, section 2.1c.
  Setup adds "OmniIngest" to Settings > Apps. There, "Modify" changes the
  account of the service, and "Uninstall" removes it.
  For an unattended install (/quiet) and the exit codes, type
  OmniIngest-Setup.exe /?  and refer to docs\ADMIN_GUIDE.md, section 2.

INSTALL FROM THIS FOLDER (command line, the alternative)
  1. Copy this folder to the PC, or unzip the release on the PC.
     NOTE: Start Install.cmd from a local folder, not from a mapped network
     drive. The elevated session does not see your drive letters.
  2. Double-click Install.cmd. Give administrator rights.
  3. When Install.cmd asks, give the Dalet watchfolder (a local folder or
     \\server\share).
  4. Install.cmd shows "OmniDownloader is running". Then open
     http://127.0.0.1:8080/admin ON THIS COMPUTER and sign in as
     Admin / Admin (the first-run account; it works only from this
     computer). The setup wizard opens automatically. It replaces that
     account with your own administrator and shows the steps for the
     watchfolder and the mailbox.
     - To let the MCR desks open the panel without a sign-in, select
       Intermediate in the wizard. Then enter the newsroom network in its
       Network step. You can start the wizard again later from the admin
       page.
     - A watchfolder on a NAS or on a share with an IP address needs a
       service account. The wizard tells you what to do.

  Install.cmd installs to C:\OmniIngest as the Windows service
  "OmniIngestService". The service starts with Windows and restarts
  automatically after a failure. The panel is on port 8080. Install.cmd opens
  this port in the firewall for domain and private networks.

  The service runs as the virtual account NT SERVICE\OmniIngestService (no
  password). It can write only to its own data, temp, logs, archive, bin,
  config.json and a local watchfolder. "--account LocalSystem" opts out.
  An upgrade keeps the current account. To change an old installation, type:
       Install.cmd --account "NT SERVICE\OmniIngestService"

  CAUTION: A network watchfolder needs a domain account that can write to it,
  or the computer account of this PC with rights on the share. If not, the
  delivery fails after the system made a correct file. Example:
       Install.cmd --watchfolder "\\dalet\ingest" --account "DOMAIN\svc_omni"
  Other options:  --dir D:\OmniIngest   --port 8081   --yes   --no-firewall

MOVE AN EXISTING INSTALLATION ON THE SAME PC (for example D:\OmniDownloader)
  1. Stop the old installation first (close its console window).
  2. Type:
       Install.cmd --import D:\OmniDownloader
  The configuration, the database, the keys and the seeds come with it. The
  watchfolder stays at its location.
  NOTE: Keys work only on the PC where you saved them. On a different PC,
  enter them again in Admin.

UPGRADE
  1. Run the new OmniIngest-Setup-<version>-<date>-<arch>.exe. It finds the
     installation.
  2. Click "Upgrade to <version>", then "Upgrade".
  Alternatively, unzip the new release and run its Install.cmd.
  The upgrade stops the service, replaces the program and the tools, and
  starts the service again. Setup waits a maximum of 4 minutes for the
  service to answer. The data, the configuration, the passwords, the keys
  and the service account stay. If the new version does not start, the
  previous version comes back automatically.

UNINSTALL
  Installed with Setup: Settings > Apps > OmniIngest > Uninstall, then
  "Remove". This removes the service, the firewall rule, the Apps entry and
  the program files. The configuration, the database and the logs stay.
  CAUTION: To remove the data also, select the box that removes it. Setup
  then shows a second page with a list of what it removes. Its default
  button is "Cancel". Click "Remove" there to continue.
  Setup never touches the watchfolder.

  Uninstall.cmd removes only the service and the firewall rule. The folder
  C:\OmniIngest (database, configuration, logs) stays. Delete it manually.

REQUIREMENTS
  - Windows 10/11 or Windows Server 2019+, 64-bit.
  - Microsoft Edge or Google Chrome (to read news pages).
  - Internet access (yt-dlp and Deno update automatically each night).
  - Free disk space: new jobs do not start below 5 GB free.
  Nothing more: the C++ runtime that the tools need is in bin\.

CHECK
  SHA256SUMS.txt gives the checksum of each file.
  Logs: C:\OmniIngest\logs   Setup log: C:\OmniIngest\setup.log
  Health: http://127.0.0.1:8080/api/health

GUIDES
  docs\USER_GUIDE.md     docs\USER_GUIDE.el.md    the MCR desk and the
                                                  journalist panel
  docs\ADMIN_GUIDE.md    docs\ADMIN_GUIDE.el.md   installation, configuration,
                                                  cookies, toolchain,
                                                  troubleshooting
  docs\RELEASE_NOTES.md  docs\RELEASE_NOTES.el.md the features, the on-air
                                                  format and the known
                                                  limits of this version

---------------------------------------------------------------------------

ΕΛΛΗΝΙΚΑ: ΣΥΝΤΟΜΕΣ ΟΔΗΓΙΕΣ ΓΙΑ ΤΟΝ ΔΙΑΧΕΙΡΙΣΤΗ

ΕΓΚΑΤΑΣΤΑΣΗ ΜΕ ΤΟ SETUP (νέος υπολογιστής· ο συνήθης τρόπος)
  1. Αντιγράψτε το OmniIngest-Setup-<version>-<date>-<arch>.exe στον
     υπολογιστή. Είναι δίπλα σε αυτό το zip.
     Το <arch> είναι x64 ή arm64. Ένας server 64-bit με επεξεργαστή
     Intel/AMD χρειάζεται τα αρχεία x64.
  2. Ελέγξτε το αρχείο. Στο PowerShell, γράψτε:
       (Get-FileHash .\OmniIngest-Setup-<version>-<date>-<arch>.exe).Hash
     Το αποτέλεσμα πρέπει να είναι ίδιο με την πρώτη λέξη του αρχείου
     OmniIngest-Setup-<version>-<date>-<arch>.exe.sha256 (κεφαλαία ή πεζά δεν
     έχουν σημασία). Αν δεν είναι ίδιο, μην τρέξετε το αρχείο: αντιγράψτε το
     ξανά.
  3. Κάντε διπλό κλικ στο αρχείο.
     ΣΗΜΕΙΩΣΗ: Το αρχείο δεν έχει ψηφιακή υπογραφή. Την πρώτη φορά, τα
     Windows μπορεί να δείξουν «Τα Windows προστάτευσαν τον υπολογιστή σας»
     (Windows protected your PC). Πατήστε «Περισσότερες πληροφορίες» (More
     info) και μετά «Εκτέλεση οπωσδήποτε» (Run anyway).
  4. Όταν τα Windows ζητήσουν δικαιώματα διαχειριστή, πατήστε «Ναι».
     Οι σελίδες είναι στα ελληνικά όταν η γλώσσα των Windows είναι τα
     ελληνικά, αλλιώς στα αγγλικά (το /lang el ή /lang en επιλέγει).
  5. Σε κάθε σελίδα, απαντήστε στην ερώτηση:
       - Ο φάκελος: πατήστε «Εγκατάσταση» (C:\OmniIngest), ή πρώτα
         «Αλλαγή φακέλου…» για άλλον φάκελο.
       - Ο λογαριασμός της υπηρεσίας: επιλέξτε «Ο ενσωματωμένος λογαριασμός
         υπηρεσίας (συνιστάται)» για watchfolder σε αυτόν τον υπολογιστή, ή
         σε κοινόχρηστο φάκελο που δέχεται τον λογαριασμό του υπολογιστή.
         Επιλέξτε «Ένας λογαριασμός των Windows…» για NAS ή για κοινόχρηστο
         φάκελο που ζητά όνομα χρήστη. Τα Windows ζητούν τότε τον κωδικό του.
       - Η σύνοψη: διαβάστε την και πατήστε «Εγκατάσταση».
  6. Το Setup εγκαθιστά και ξεκινά την υπηρεσία. Μετά γράφει «Το OmniIngest
     εγκαταστάθηκε.»
  7. Πατήστε «Κλείσιμο». Η σελίδα διαχείρισης ανοίγει στον φυλλομετρητή
     αυτού του υπολογιστή.
  8. Συνδεθείτε ως Admin / Admin. Είναι ο λογαριασμός πρώτης εκκίνησης.
     Λειτουργεί μόνο από αυτόν τον υπολογιστή. Ο οδηγός ρύθμισης συνεχίζει
     από εκεί: αντικαθιστά αυτόν τον λογαριασμό με δικό σας διαχειριστή και
     δείχνει τα βήματα για το watchfolder και το email.
     ΣΗΜΕΙΩΣΗ: Αν ο φάκελος έχει τη βάση δεδομένων μιας προηγούμενης
     εγκατάστασης (κατάργηση που κράτησε τα δεδομένα), δεν υπάρχει
     λογαριασμός πρώτης εκκίνησης. Συνδεθείτε με τον διαχειριστή εκείνης της
     εγκατάστασης, όπως γράφει η τελευταία σελίδα.

  Αν το Setup γράψει «Η εγκατάσταση δεν μπορεί να συνεχιστεί», δεν άλλαξε
  τίποτα. Η αιτία και η ενέργεια είναι στο docs\ADMIN_GUIDE.el.md, ενότητα
  2.1c. Το Setup προσθέτει το «OmniIngest» στις Ρυθμίσεις > Εφαρμογές. Εκεί,
  το «Τροποποίηση» αλλάζει τον λογαριασμό της υπηρεσίας και το «Κατάργηση
  εγκατάστασης» την αφαιρεί. Για αθόρυβη εγκατάσταση (/quiet) και κωδικούς
  εξόδου, γράψτε OmniIngest-Setup.exe /?  και δείτε το docs\ADMIN_GUIDE.el.md,
  ενότητα 2.

ΕΓΚΑΤΑΣΤΑΣΗ ΑΠΟ ΑΥΤΟΝ ΤΟΝ ΦΑΚΕΛΟ (γραμμή εντολών, εναλλακτικά)
  1. Αντιγράψτε τον φάκελο στον υπολογιστή.
     ΣΗΜΕΙΩΣΗ: Ξεκινήστε το Install.cmd από τοπικό φάκελο, όχι από
     αντιστοιχισμένη μονάδα δικτύου. Η περίοδος λειτουργίας με δικαιώματα
     διαχειριστή δεν βλέπει τα γράμματα μονάδων σας.
  2. Κάντε διπλό κλικ στο Install.cmd. Δώστε δικαιώματα διαχειριστή.
  3. Όταν το Install.cmd ρωτήσει, δώστε το watchfolder του Dalet.
  4. Ανοίξτε http://127.0.0.1:8080/admin ΣΕ ΑΥΤΟΝ ΤΟΝ ΥΠΟΛΟΓΙΣΤΗ και
     συνδεθείτε ως Admin / Admin. Ο οδηγός ρύθμισης ανοίγει αυτόματα.
     - Για να ανοίγουν οι θέσεις MCR τη σελίδα χωρίς σύνδεση, επιλέξτε
       Intermediate στον οδηγό και δώστε το δίκτυο της σύνταξης στο βήμα
       Network. Μπορείτε να ξεκινήσετε τον οδηγό ξανά αργότερα από τη σελίδα
       διαχείρισης.
     - Ένα watchfolder σε NAS ή σε κοινόχρηστο φάκελο με διεύθυνση IP
       χρειάζεται λογαριασμό υπηρεσίας. Ο οδηγός σάς λέει τι κάνετε.

  ΠΡΟΣΟΧΗ: Ένα watchfolder δικτύου χρειάζεται λογαριασμό τομέα με δικαίωμα
  εγγραφής, ή τον λογαριασμό αυτού του υπολογιστή με δικαιώματα στον
  κοινόχρηστο φάκελο. Αλλιώς η παράδοση αποτυγχάνει αφού το σύστημα έφτιαξε
  ένα σωστό αρχείο.

ΑΝΑΒΑΘΜΙΣΗ
  1. Τρέξτε το νέο OmniIngest-Setup-<version>-<date>-<arch>.exe.
  2. Πατήστε «Αναβάθμιση στην έκδοση …» και μετά «Αναβάθμιση».
  Εναλλακτικά, τρέξτε το Install.cmd της νέας έκδοσης. Τα δεδομένα, οι
  ρυθμίσεις, οι κωδικοί, τα κλειδιά και ο λογαριασμός της υπηρεσίας μένουν.
  Αν η νέα έκδοση δεν ξεκινήσει, η προηγούμενη επανέρχεται αυτόματα.

ΚΑΤΑΡΓΗΣΗ
  Ρυθμίσεις > Εφαρμογές > OmniIngest > Κατάργηση εγκατάστασης (εγκατάσταση με
  το Setup), και μετά «Κατάργηση». Ή τρέξτε το Uninstall.cmd, που αφαιρεί
  μόνο την υπηρεσία και τον κανόνα του τείχους προστασίας. Οι ρυθμίσεις, η
  βάση δεδομένων και τα αρχεία καταγραφής μένουν.
  ΠΡΟΣΟΧΗ: Για να αφαιρέσετε και τα δεδομένα, επιλέξτε το πλαίσιο που τα
  αφαιρεί. Το Setup δείχνει τότε δεύτερη σελίδα με τη λίστα όσων αφαιρεί. Το
  προεπιλεγμένο κουμπί της είναι το «Άκυρο». Πατήστε εκεί «Κατάργηση» για να
  συνεχίσετε.
  Το watchfolder του Dalet δεν αλλάζει ποτέ.

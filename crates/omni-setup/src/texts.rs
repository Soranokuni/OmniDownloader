//! Every sentence Setup's pages say, in Greek and English (P13.1c): one table,
//! one key per string, placeholders `{0}`, `{1}`. The installer's own lines
//! (progress details, refusals) stay in English inside these translated frames.

use omni_cli::install::Step;

/// The language of the pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    El,
    En,
}

impl Lang {
    /// `el` or `en`, any case.
    pub fn parse(s: &str) -> Option<Lang> {
        match s.trim().to_ascii_lowercase().as_str() {
            "el" => Some(Lang::El),
            "en" => Some(Lang::En),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Lang::El => "el",
            Lang::En => "en",
        }
    }

    /// Greek for a Greek Windows display language (primary language 0x08), English otherwise.
    pub fn from_langid(langid: u16) -> Lang {
        if langid & 0x3ff == 0x08 {
            Lang::El
        } else {
            Lang::En
        }
    }

    /// The Windows display language of this user.
    pub fn detect() -> Lang {
        #[cfg(windows)]
        {
            // SAFETY: no arguments; returns a LANGID.
            Lang::from_langid(unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() })
        }
        #[cfg(not(windows))]
        {
            Lang::En
        }
    }
}

macro_rules! texts {
    ($($key:ident => $en:expr, $el:expr;)*) => {
        /// A string of the pages.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum T {
            $($key),*
        }

        impl T {
            pub const ALL: &'static [T] = &[$(T::$key),*];

            pub fn en(self) -> &'static str {
                match self {
                    $(T::$key => $en),*
                }
            }

            pub fn el(self) -> &'static str {
                match self {
                    $(T::$key => $el),*
                }
            }
        }
    };
}

texts! {
    Title => "OmniIngest Setup {0}", "Εγκατάσταση OmniIngest {0}";
    BtnCancel => "Cancel", "Άκυρο";
    BtnBack => "< Back", "< Πίσω";
    BtnNext => "Next >", "Επόμενο >";
    BtnClose => "Close", "Κλείσιμο";
    BtnInstall => "Install", "Εγκατάσταση";
    BtnUpgrade => "Upgrade", "Αναβάθμιση";
    BtnChange => "Change", "Αλλαγή";
    BtnRemove => "Remove", "Κατάργηση";
    BtnWait => "Wait…", "Περιμένετε…";

    WelcomeNewMain => "Install OmniIngest {0}", "Εγκατάσταση του OmniIngest {0}";
    WelcomeNewContent =>
        "Setup installs OmniIngest in this folder:\n{0}\n\nAfter the installation, set the watchfolder and the mailbox in the setup wizard on the admin page.",
        "Το πρόγραμμα εγκατάστασης εγκαθιστά το OmniIngest σε αυτόν τον φάκελο:\n{0}\n\nΜετά την εγκατάσταση, ορίστε τον φάκελο παρακολούθησης (watchfolder) και το γραμματοκιβώτιο στον οδηγό ρύθμισης της σελίδας διαχείρισης.";
    LinkInstall => "Install\nInstall OmniIngest and its Windows service in this folder.",
        "Εγκατάσταση\nΕγκαταστήστε το OmniIngest και την υπηρεσία του στα Windows σε αυτόν τον φάκελο.";
    LinkChangeFolder => "Change folder…\nChoose another folder for the installation.",
        "Αλλαγή φακέλου…\nΕπιλέξτε άλλον φάκελο για την εγκατάσταση.";
    WelcomeFoundMain => "OmniIngest is installed on this computer", "Το OmniIngest είναι εγκατεστημένο σε αυτόν τον υπολογιστή";
    FoundFolder => "Folder: {0}", "Φάκελος: {0}";
    FoundVersion => "Version: {0}", "Έκδοση: {0}";
    FoundAccount => "The service runs as: {0}", "Η υπηρεσία εκτελείται ως: {0}";
    FoundNoService => "The OmniIngest service is not registered in Windows.", "Η υπηρεσία OmniIngest δεν είναι καταχωρημένη στα Windows.";
    FoundWhat => "Select one of these operations:", "Επιλέξτε μία από αυτές τις ενέργειες:";
    LinkUpgrade => "Upgrade to {0}\nSetup keeps the settings, the database and the service account.",
        "Αναβάθμιση στην έκδοση {0}\nΤο πρόγραμμα εγκατάστασης κρατά τις ρυθμίσεις, τη βάση δεδομένων και τον λογαριασμό της υπηρεσίας.";
    LinkChangeAccount => "Change the account the service runs as", "Αλλαγή του λογαριασμού με τον οποίο εκτελείται η υπηρεσία";
    LinkRemove => "Remove OmniIngest", "Κατάργηση του OmniIngest";

    AccountMain => "Select the account for the OmniIngest service", "Επιλέξτε τον λογαριασμό της υπηρεσίας OmniIngest";
    AccountContent =>
        "The built-in service account can use the folders on this computer. It can use a network share only if the share gives access to the account of this computer.\n\nFor a NAS, or for a share that asks for a user name, use a Windows account.",
        "Ο ενσωματωμένος λογαριασμός υπηρεσίας έχει πρόσβαση στους φακέλους αυτού του υπολογιστή. Έχει πρόσβαση σε κοινόχρηστο φάκελο δικτύου μόνο αν ο φάκελος δίνει πρόσβαση στον λογαριασμό αυτού του υπολογιστή.\n\nΓια NAS, ή για κοινόχρηστο φάκελο που ζητά όνομα χρήστη, χρησιμοποιήστε λογαριασμό των Windows.";
    AccountNow => "The service runs as {0} now.", "Τώρα η υπηρεσία εκτελείται ως {0}.";
    AccountRefused => "Setup cannot use this account:", "Το πρόγραμμα εγκατάστασης δεν μπορεί να χρησιμοποιήσει αυτόν τον λογαριασμό:";
    RadioBuiltIn => "The built-in service account (recommended)", "Ο ενσωματωμένος λογαριασμός υπηρεσίας (συνιστάται)";
    RadioWindows => "A Windows account…", "Ένας λογαριασμός των Windows…";
    RadioGiven => "{0}, from the command line", "{0}, από τη γραμμή εντολών";
    CredCaption => "OmniIngest service account", "Λογαριασμός της υπηρεσίας OmniIngest";
    CredMessage =>
        "Type the Windows account for the OmniIngest service and its password. Use the form DOMAIN\\user, or .\\user for an account of this computer.",
        "Πληκτρολογήστε τον λογαριασμό των Windows για την υπηρεσία OmniIngest και τον κωδικό πρόσβασής του. Χρησιμοποιήστε τη μορφή ΤΟΜΕΑΣ\\χρήστης, ή .\\χρήστης για λογαριασμό αυτού του υπολογιστή.";
    FolderTitle => "Choose the folder for OmniIngest", "Επιλέξτε τον φάκελο του OmniIngest";

    SummaryInstallMain => "Ready to install OmniIngest {0}", "Όλα είναι έτοιμα για την εγκατάσταση του OmniIngest {0}";
    SummaryUpgradeMain => "Ready to upgrade OmniIngest to {0}", "Όλα είναι έτοιμα για την αναβάθμιση του OmniIngest στην έκδοση {0}";
    SummaryChangeMain => "Ready to change the service account", "Όλα είναι έτοιμα για την αλλαγή του λογαριασμού της υπηρεσίας";
    SumFolder => "Setup will install OmniIngest in {0}.", "Το πρόγραμμα εγκατάστασης θα εγκαταστήσει το OmniIngest στον φάκελο {0}.";
    SumUpgradeFolder => "Setup will upgrade the installation in {0}.", "Το πρόγραμμα εγκατάστασης θα αναβαθμίσει την εγκατάσταση στον φάκελο {0}.";
    SumChangeFolder => "The installation in {0} keeps its files and settings.", "Η εγκατάσταση στον φάκελο {0} κρατά τα αρχεία και τις ρυθμίσεις της.";
    SumAccount => "The service will run as {0}.", "Η υπηρεσία θα εκτελείται ως {0}.";
    SumService => "Setup will install and start the OmniIngest Windows service. After that, Windows starts the service automatically a short time after each start of Windows. If the service stops because of an error, Windows starts it again.",
        "Το πρόγραμμα εγκατάστασης θα εγκαταστήσει και θα ξεκινήσει την υπηρεσία OmniIngest των Windows. Στη συνέχεια, τα Windows ξεκινούν την υπηρεσία αυτόματα λίγο μετά από κάθε εκκίνηση των Windows. Αν η υπηρεσία σταματήσει λόγω σφάλματος, τα Windows την ξεκινούν ξανά.";
    SumFirewall => "Setup will add a rule to Windows Firewall. The rule opens port {0} of the web pages on domain networks and private networks.",
        "Το πρόγραμμα εγκατάστασης θα προσθέσει κανόνα στο Τείχος προστασίας των Windows. Ο κανόνας ανοίγει τη θύρα {0} των σελίδων web στα δίκτυα τομέα και στα ιδιωτικά δίκτυα.";
    SumNoFirewall => "Setup will not add a firewall rule.", "Το πρόγραμμα εγκατάστασης δεν θα προσθέσει κανόνα στο τείχος προστασίας.";
    SumKeeps => "Setup keeps the settings, the database and the service account.",
        "Το πρόγραμμα εγκατάστασης κρατά τις ρυθμίσεις, τη βάση δεδομένων και τον λογαριασμό της υπηρεσίας.";
    SumKeepsData => "Setup keeps the settings and the database.", "Το πρόγραμμα εγκατάστασης κρατά τις ρυθμίσεις και τη βάση δεδομένων.";
    SumUpgradeBack => "If the new version does not start, Setup puts the previous version back.",
        "Αν η νέα έκδοση δεν ξεκινήσει, το πρόγραμμα εγκατάστασης επαναφέρει την προηγούμενη έκδοση.";
    SumChangeBack => "Setup will restart the service with the new account. If the service does not start, Setup puts the previous state back.",
        "Το πρόγραμμα εγκατάστασης θα επανεκκινήσει την υπηρεσία με τον νέο λογαριασμό. Αν η υπηρεσία δεν ξεκινήσει, το πρόγραμμα εγκατάστασης επαναφέρει την προηγούμενη κατάσταση.";
    SumNotes => "Read these notes before you continue:", "Διαβάστε αυτές τις σημειώσεις πριν συνεχίσετε:";
    ShareHeading => "The watchfolder is on a network share", "Ο φάκελος παρακολούθησης είναι σε κοινόχρηστο φάκελο δικτύου";
    ShareAdvice => "With the built-in service account, the service possibly cannot write to this share. To select a Windows account, click «< Back».",
        "Με τον ενσωματωμένο λογαριασμό υπηρεσίας, η υπηρεσία πιθανόν δεν μπορεί να γράψει σε αυτόν τον φάκελο. Για να επιλέξετε λογαριασμό των Windows, πατήστε «< Πίσω».";

    ProgInstallMain => "Setup installs OmniIngest {0}…", "Το πρόγραμμα εγκατάστασης εγκαθιστά το OmniIngest {0}…";
    ProgUpgradeMain => "Setup upgrades OmniIngest to {0}…", "Το πρόγραμμα εγκατάστασης αναβαθμίζει το OmniIngest στην έκδοση {0}…";
    ProgChangeMain => "Setup changes the service account…", "Το πρόγραμμα εγκατάστασης αλλάζει τον λογαριασμό της υπηρεσίας…";
    ProgRemoveMain => "Setup removes OmniIngest…", "Το πρόγραμμα εγκατάστασης καταργεί το OmniIngest…";
    ProgWait => "Setup continues automatically when the work is complete. The first start of the service can take some minutes.",
        "Το πρόγραμμα εγκατάστασης συνεχίζει αυτόματα όταν ολοκληρωθεί η εργασία. Η πρώτη εκκίνηση της υπηρεσίας μπορεί να διαρκέσει μερικά λεπτά.";
    ProgNow => "Current step: {0}", "Τρέχον βήμα: {0}";
    DetailsShow => "Show details", "Εμφάνιση λεπτομερειών";
    DetailsHide => "Hide details", "Απόκρυψη λεπτομερειών";
    StepPlan => "Setup prepares the work.", "Το πρόγραμμα εγκατάστασης προετοιμάζει την εργασία.";
    StepImport => "Setup imports the settings and data of the previous installation.",
        "Το πρόγραμμα εγκατάστασης εισάγει τις ρυθμίσεις και τα δεδομένα της προηγούμενης εγκατάστασης.";
    StepAccount => "Setup checks the service account.", "Το πρόγραμμα εγκατάστασης ελέγχει τον λογαριασμό της υπηρεσίας.";
    StepStop => "Setup stops the service.", "Το πρόγραμμα εγκατάστασης σταματά την υπηρεσία.";
    StepCopy => "Setup copies the program files.", "Το πρόγραμμα εγκατάστασης αντιγράφει τα αρχεία του προγράμματος.";
    StepConfig => "Setup writes the settings.", "Το πρόγραμμα εγκατάστασης αποθηκεύει τις ρυθμίσεις.";
    StepRegister => "Setup registers the Windows service.", "Το πρόγραμμα εγκατάστασης καταχωρεί την υπηρεσία στα Windows.";
    StepRights => "Setup sets the folder permissions.", "Το πρόγραμμα εγκατάστασης ορίζει τα δικαιώματα στους φακέλους.";
    StepFirewall => "Setup adds the firewall rule.", "Το πρόγραμμα εγκατάστασης προσθέτει τον κανόνα στο τείχος προστασίας.";
    StepStart => "Setup starts the service.", "Το πρόγραμμα εγκατάστασης ξεκινά την υπηρεσία.";
    StepHealth => "Setup waits for an answer from the service.", "Το πρόγραμμα εγκατάστασης περιμένει απάντηση από την υπηρεσία.";
    StepRollback => "Setup puts the previous state back.", "Το πρόγραμμα εγκατάστασης επαναφέρει την προηγούμενη κατάσταση.";
    StepDone => "Setup completes the work.", "Το πρόγραμμα εγκατάστασης ολοκληρώνει την εργασία.";

    FinInstalledMain => "OmniIngest is installed.", "Το OmniIngest εγκαταστάθηκε.";
    FinInstalledContent =>
        "The admin page opens in your browser now. Sign in as Admin / Admin. This first-run account operates only in a browser on this computer. Continue with the setup wizard on the admin page.",
        "Η σελίδα διαχείρισης ανοίγει τώρα στο πρόγραμμα περιήγησης. Συνδεθείτε ως Admin / Admin. Αυτός ο λογαριασμός πρώτης εκκίνησης λειτουργεί μόνο σε πρόγραμμα περιήγησης αυτού του υπολογιστή. Συνεχίστε με τον οδηγό ρύθμισης στη σελίδα διαχείρισης.";
    FinInstalledKeptContent =>
        "The admin page opens in your browser now. This folder already had a database, and Setup kept it. Sign in with the administrator account of this installation.",
        "Η σελίδα διαχείρισης ανοίγει τώρα στο πρόγραμμα περιήγησης. Ο φάκελος είχε ήδη βάση δεδομένων, και το πρόγραμμα εγκατάστασης την κράτησε. Συνδεθείτε με τον λογαριασμό διαχειριστή αυτής της εγκατάστασης.";
    FinAddress => "Admin page: {0}", "Σελίδα διαχείρισης: {0}";
    FinUpgraded => "OmniIngest was upgraded to {0}.", "Το OmniIngest αναβαθμίστηκε στην έκδοση {0}.";
    FinAccount => "The service now runs as {0}.", "Η υπηρεσία εκτελείται πλέον ως {0}.";
    FinTray => "The OmniIngest icon in the notification area shows the status of the service. The icon starts when a user signs in to Windows.",
        "Το εικονίδιο OmniIngest στην περιοχή ειδοποιήσεων δείχνει την κατάσταση της υπηρεσίας. Το εικονίδιο ξεκινά όταν ένας χρήστης συνδέεται στα Windows.";
    FinRemovedMain => "The removal is complete", "Η κατάργηση ολοκληρώθηκε";
    FinRolledBackMain => "Setup put the previous state back", "Το πρόγραμμα εγκατάστασης επανέφερε την προηγούμενη κατάσταση";
    FinNotBackMain => "Setup could not put back all of the previous state", "Το πρόγραμμα εγκατάστασης δεν επανέφερε όλη την προηγούμενη κατάσταση";
    FinFailedMain => "Setup could not complete the work", "Το πρόγραμμα εγκατάστασης δεν ολοκλήρωσε την εργασία";
    FinLog => "The details are in {0}.", "Οι λεπτομέρειες είναι στο αρχείο {0}.";
    WorkerStopped => "Setup stopped unexpectedly during the work. The OmniIngest service is possibly stopped. Start Setup again.",
        "Το πρόγραμμα εγκατάστασης σταμάτησε απρόσμενα κατά την εργασία. Η υπηρεσία OmniIngest πιθανόν είναι σταματημένη. Ξεκινήστε ξανά το πρόγραμμα εγκατάστασης.";
    FinRefusedMain => "Setup cannot continue", "Το πρόγραμμα εγκατάστασης δεν μπορεί να συνεχίσει";
    FinNothingChanged => "Setup did not change anything.", "Το πρόγραμμα εγκατάστασης δεν άλλαξε τίποτα.";

    RemoveMain => "Remove OmniIngest from this computer?", "Να καταργηθεί το OmniIngest από αυτόν τον υπολογιστή;";
    RemoveData =>
        "Also remove the database, the saved passwords and keys, the settings, the backups, the logs, the temporary files and the archive of delivered videos from the installation folder",
        "Κατάργηση επίσης της βάσης δεδομένων, των αποθηκευμένων κωδικών και κλειδιών, των ρυθμίσεων, των αντιγράφων ασφαλείας, των αρχείων καταγραφής, των προσωρινών αρχείων και του αρχείου των παραδομένων βίντεο από τον φάκελο εγκατάστασης";

    BoxDeclined => "Setup needs administrator rights. The Windows prompt was declined. Setup did not change anything.",
        "Το πρόγραμμα εγκατάστασης χρειάζεται δικαιώματα διαχειριστή. Η ερώτηση των Windows απορρίφθηκε. Το πρόγραμμα εγκατάστασης δεν άλλαξε τίποτα.";
    BoxNotElevated => "Setup needs administrator rights. Start Setup again and select «Yes» in the Windows prompt.",
        "Το πρόγραμμα εγκατάστασης χρειάζεται δικαιώματα διαχειριστή. Ξεκινήστε ξανά το πρόγραμμα εγκατάστασης και επιλέξτε «Ναι» στην ερώτηση των Windows.";
    BoxNoStart => "Setup could not start with administrator rights:", "Το πρόγραμμα εγκατάστασης δεν μπόρεσε να ξεκινήσει με δικαιώματα διαχειριστή:";
}

/// The string `key` in `lang`.
pub fn tr(lang: Lang, key: T) -> &'static str {
    match lang {
        Lang::El => key.el(),
        Lang::En => key.en(),
    }
}

/// `key` in `lang` with `{0}`, `{1}`, … replaced by `args`.
pub fn fmt(lang: Lang, key: T, args: &[&str]) -> String {
    let mut out = tr(lang, key).to_string();
    for (i, a) in args.iter().enumerate() {
        out = out.replace(&format!("{{{i}}}"), a);
    }
    out
}

/// What the progress page says the installer is doing.
pub fn step_key(step: Step) -> T {
    match step {
        Step::Plan => T::StepPlan,
        Step::Import => T::StepImport,
        Step::Account => T::StepAccount,
        Step::Stop => T::StepStop,
        Step::Copy => T::StepCopy,
        Step::Config => T::StepConfig,
        Step::Register => T::StepRegister,
        Step::Rights => T::StepRights,
        Step::Firewall => T::StepFirewall,
        Step::Start => T::StepStart,
        Step::Health => T::StepHealth,
        Step::Rollback => T::StepRollback,
        Step::Done => T::StepDone,
    }
}

/// The `{n}` placeholders of `s`, sorted.
pub fn placeholders(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) if !after[..end].is_empty() && after[..end].chars().all(|c| c.is_ascii_digit()) => {
                out.push(after[..end].to_string());
                rest = &after[end + 1..];
            }
            _ => rest = after,
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_greek(c: char) -> bool {
        ('\u{0370}'..='\u{03FF}').contains(&c) || ('\u{1F00}'..='\u{1FFF}').contains(&c)
    }

    #[test]
    fn every_key_has_a_string_in_both_languages() {
        assert!(T::ALL.len() > 50);
        for k in T::ALL {
            assert!(!k.en().trim().is_empty(), "{k:?} en");
            assert!(!k.el().trim().is_empty(), "{k:?} el");
        }
    }

    #[test]
    fn both_languages_use_the_same_placeholders() {
        for k in T::ALL {
            assert_eq!(placeholders(k.en()), placeholders(k.el()), "{k:?}");
        }
        assert_eq!(placeholders("a {1} b {0} {x} {}"), ["0", "1"]);
    }

    #[test]
    fn no_greek_string_is_an_untranslated_copy() {
        for k in T::ALL {
            let (en, el) = (k.en(), k.el());
            assert!(el.chars().any(is_greek), "{k:?}: no Greek letter in {el:?}");
            assert!(!el.contains(en), "{k:?}: the Greek string still holds the English one");
            // Every English sentence of more than two words is gone from the Greek one.
            for sentence in en.split(['.', '\n', ':', ';']).map(str::trim).filter(|s| s.split_whitespace().count() > 2) {
                assert!(!el.contains(sentence), "{k:?}: {sentence:?} is untranslated");
            }
        }
    }

    #[test]
    fn every_step_has_its_own_label() {
        let steps = [
            Step::Plan,
            Step::Import,
            Step::Account,
            Step::Stop,
            Step::Copy,
            Step::Config,
            Step::Register,
            Step::Rights,
            Step::Firewall,
            Step::Start,
            Step::Health,
            Step::Rollback,
            Step::Done,
        ];
        let keys: Vec<T> = steps.iter().map(|s| step_key(*s)).collect();
        for (i, k) in keys.iter().enumerate() {
            assert!(!keys[i + 1..].contains(k), "{k:?} twice");
        }
    }

    #[test]
    fn placeholders_are_filled_and_the_language_is_read_from_windows() {
        assert_eq!(fmt(Lang::En, T::Title, &["1.0.0"]), "OmniIngest Setup 1.0.0");
        assert_eq!(fmt(Lang::El, T::FinAccount, &[r"NEWSROOM\svc_test"]), r"Η υπηρεσία εκτελείται πλέον ως NEWSROOM\svc_test.");
        assert_eq!(Lang::from_langid(0x0408), Lang::El);
        assert_eq!(Lang::from_langid(0x0409), Lang::En);
        assert_eq!(Lang::from_langid(0x0809), Lang::En);
        assert_eq!(Lang::parse(" EL "), Some(Lang::El));
        assert_eq!(Lang::parse("de"), None);
    }
}

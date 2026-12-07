use omni_email::decontaminate::decontaminate_email_body;

#[test]
fn test_complex_greek_email_decontamination() {
    let email_body = r#"
    ΘΕΜΑΤΑ ΓΙΑ ΜΟΝΤΑΖ - ΑΝΝΑ ΠΑΠΑΔΑΚΗ

    1. ΠΑΡΕΛΑΣΗ ΣΤΟ ΗΡΑΚΛΕΙΟ
    https://www.lifo.gr/now/sport/eimaste-oloi-mia-oikogeneia
    ΓΙΑ ΠΛΑΝΑ: https://www.youtube.com/watch?v=sample123

    2. ΣΥΝΕΝΤΕΥΞΗ ΠΕΡΙΦΕΡΕΙΑΡΧΗ
    https://www.youtube.com/watch?v=sample456

    --
    Απεστάλη από το Outlook για Android
    https://aka.ms/AAb9ysg
    Sent from my iPhone
    Αυτό το μήνυμα ηλεκτρονικού ταχυδρομείου προορίζεται αποκλειστικά για τον παραλήπτη.
    "#;

    let cleaned = decontaminate_email_body(email_body);

    assert!(cleaned.contains("1. ΠΑΡΕΛΑΣΗ ΣΤΟ ΗΡΑΚΛΕΙΟ"));
    assert!(cleaned.contains("ΓΙΑ ΠΛΑΝΑ: https://www.youtube.com/watch?v=sample123"));
    assert!(cleaned.contains("2. ΣΥΝΕΝΤΕΥΞΗ ΠΕΡΙΦΕΡΕΙΑΡΧΗ"));
    assert!(cleaned.contains("https://www.youtube.com/watch?v=sample456"));

    // Verify all noise is cleanly removed
    assert!(!cleaned.contains("Outlook για Android"));
    assert!(!cleaned.contains("aka.ms"));
    assert!(!cleaned.contains("Sent from my iPhone"));
}

//! Word categories, so that wording never seen in training still means something to the model.
//! A trailing * matches any ending.

const CLASSES: &[(&str, &str)] = &[
    ("code", "code codes passcode* pin otp otps password* passphrase token tan mfa tfa verfication verificaton cod otc passkey digits pincode"),
    ("auth", "verif* authentic* authoris* authoriz* auth confirm* validat* 2fa fa factor onetime one-time identity secur* protect* approv* challenge"),
    ("sign", "login* logon log logging logged sign signin sign-in signing signup register* registration activat* access unlock* account accounts enrol* pair* link* recover* reset* restor*"),
    ("enter", "enter* type typing typed key input use using submit* paste copy fill provide punch pop put tap insert supply quote"),
    ("is", "is are was = equals here below following shown"),
    ("expire", "expir* valid minute* min mins hour* hr hrs second* sec secs seconds until lasts within lapse* good soon"),
    ("secret", "share* sharing disclose forward* secret private anyone nobody reveal* tell asks ask"),
    ("ignore", "ignore disregard didn't didnt wasn't wasnt unrequested recognise recognize unexpected someone else"),
    ("dead", "old previous earlier expired superseded replaced invalid cancelled canceled used void former stale outdated obsolete instead dont don't not no longer never stopped"),
    ("new", "new latest fresh current newest updated replacement right correct works"),
    ("promo", "promo* coupon* voucher* discount* offer* sale off save saving* deal* checkout redeem* gift reward* bonus refer* shop shopping basket cart loyalty points balance credit prize entry"),
    ("order", "order* invoice* receipt* purchase* item* sku qty quantity po bill* subtotal total paid product* serial model"),
    ("ship", "ship* deliver* parcel* package* track* courier* dispatch* driver* locker* depot collect* pickup carrier warehouse"),
    ("book", "book* reserv* flight* hotel* seat* gate* ticket* itinerary boarding pnr table check-in checkin room* event* venue appointment* trip departure arrival train platform"),
    ("ref", "ref reference* case id number no nr request* claim* policy member* customer* meter employee asset registration licence license transaction* txn trace batch record file session"),
    ("phone", "call* phone tel telephone mobile text sms helpline hotline fax dial ring contact whatsapp reach ext extension"),
    ("money", "$ € £ ₹ usd eur gbp inr amount payment* pay transfer* charge* card ending balance fee price* cost refund* deposit withdraw* merchant payee"),
    ("address", "street st road rd avenue ave suite floor zip postcode postal box unit lane drive building city area county apt"),
    ("time", "am pm utc gmt monday tuesday wednesday thursday friday saturday sunday january february march april may june july august september october november december jan feb mar apr jun jul aug sep sept oct nov dec today tomorrow yesterday date year"),
    ("legal", "copyright © inc ltd llc corp gmbh plc rights reserved registered unsubscribe privacy terms vat"),
    ("meet", "meeting* webinar* conference zoom join host* agenda participant* attendee* dial-in minutes invite* calendar"),
    ("stat", "users visitors views steps calories score* average percent increase* decrease* sent delivered opened rate report* weekly monthly daily stats downloads subscribers sessions usage kwh reading"),
    ("tech", "build commit deploy* pipeline job test* error* status server version release* branch ticket* issue* bug patch log logs port pid cpu alert* incident http"),
    ("example", "example* sample* demo dummy placeholder template preview docs documentation article* phish* scam* scammer* fraudster* fake pretend* looks like such reads screenshot"),
    ("door", "wifi wi-fi wlan network door* gate entry alarm keypad entrance garage building lock box"),
    ("backup", "backup recovery codes list store safe emergency setup authenticator manual"),
    ("device", "device browser iphone android chrome safari firefox windows macos ip location laptop phone tablet"),
];

static CLUSTERS: &[u8] = include_bytes!("clusters.bin");

/// Meaning group of a common word by its hash: sorted u32 hashes, then one byte each.
pub fn cluster(h: u32) -> u32 {
    let n = CLUSTERS.len() / 5;
    let at = |i: usize| u32::from_le_bytes([CLUSTERS[4 * i], CLUSTERS[4 * i + 1], CLUSTERS[4 * i + 2], CLUSTERS[4 * i + 3]]);
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if at(mid) < h {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo < n && at(lo) == h { 1 + CLUSTERS[4 * n + lo] as u32 } else { 0 }
}

pub const COUNT: usize = CLASSES.len();

/// Bit set of the categories a lowercase word belongs to.
pub fn classes(w: &str) -> u32 {
    let hit = |list: &str| {
        list.split(' ').any(|p| match p.strip_suffix('*') {
            Some(stem) => w.starts_with(stem),
            None => w == p,
        })
    };
    CLASSES.iter().enumerate().filter(|(_, c)| hit(c.1)).fold(0, |a, (i, _)| a | 1 << i)
}

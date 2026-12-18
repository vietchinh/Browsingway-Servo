//! PGO training server (tools/build-pgo.sh): plays the part of ACT with a DPS meter overlay.
//! HTTP serves the page (index.html), PNG job icons and a web font (a Windows system font);
//! a WebSocket pushes OverlayPlugin-style CombatData once a second after the page subscribes.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use serde_json::{Value, json};

/// Starts the servers; returns the page's URL.
pub fn start() -> String {
    let websocket = listen(serve_combat_data);
    let http = listen(serve_resource);
    format!("http://{http}/?ws=ws://{websocket}/")
}

fn listen(handler: fn(TcpStream)) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handler(stream));
        }
    });
    address
}

fn serve_resource(stream: TcpStream) {
    let Some(path) = read_request_path(&stream) else { return };
    let (status, content_type, body) = resource(&path);
    let mut stream = &stream;
    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = stream.write_all(&body);
}

/// The path of a GET request, without its query; the headers are read and dropped.
fn read_request_path(stream: &TcpStream) -> Option<String> {
    let mut lines = BufReader::new(stream).lines();
    let request = lines.next()?.ok()?;
    lines.map_while(Result::ok).take_while(|header| !header.is_empty()).for_each(drop);
    let target = request.split_whitespace().nth(1)?;
    Some(target.split('?').next().unwrap_or(target).to_owned())
}

fn resource(path: &str) -> (&'static str, &'static str, Vec<u8>) {
    const NOT_FOUND: (&str, &str, Vec<u8>) = ("404 Not Found", "text/plain", Vec::new());
    let icon = path.strip_prefix("/icon/").and_then(|name| name.strip_suffix(".png")).and_then(|job| job.parse().ok());
    match (path, icon) {
        ("/", _) => ("200 OK", "text/html", include_str!("index.html").into()),
        ("/font.ttf", _) => system_font().map_or(NOT_FOUND, |font| ("200 OK", "font/ttf", font)),
        (_, Some(job)) => ("200 OK", "image/png", job_icon(job)),
        _ => NOT_FOUND,
    }
}

fn system_font() -> Option<Vec<u8>> {
    let fonts = std::path::Path::new(&std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join("Fonts");
    ["segoeui.ttf", "arial.ttf", "tahoma.ttf"].iter().find_map(|name| std::fs::read(fonts.join(name)).ok())
}

/// A 32x32 shaded disc in the job's color.
fn job_icon(job: usize) -> Vec<u8> {
    const SIZE: u32 = 32;
    let pixels: Vec<u8> = (0..SIZE * SIZE).flat_map(|i| icon_pixel(i % SIZE, i / SIZE, job)).collect();
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, SIZE, SIZE);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
    png
}

fn icon_pixel(x: u32, y: u32, job: usize) -> [u8; 4] {
    const COLORS: [[f32; 3]; 8] = [
        [168.0, 210.0, 230.0], [207.0, 38.0, 33.0], [255.0, 240.0, 220.0], [134.0, 87.0, 255.0],
        [214.0, 156.0, 0.0], [65.0, 100.0, 205.0], [145.0, 186.0, 94.0], [165.0, 121.0, 214.0],
    ];
    let distance = (x as f32 - 15.5).hypot(y as f32 - 15.5);
    let shade = 1.0 - distance / 24.0;
    let [r, g, b] = COLORS[job % COLORS.len()].map(|c| (c * shade) as u8);
    [r, g, b, ((16.0 - distance).clamp(0.0, 1.0) * 255.0) as u8]
}

fn serve_combat_data(stream: TcpStream) {
    let Ok(mut socket) = tungstenite::accept(stream) else { return };
    // The overlay subscribes first ({"call":"subscribe","events":["CombatData"]}), as with OverlayPlugin.
    if socket.read().is_err() {
        return;
    }
    let mut random = XorShift(0x9E37_79B9_7F4A_7C15);
    for second in 1.. {
        std::thread::sleep(Duration::from_secs(1));
        if socket.send(combat_data(second, &mut random).to_string().into()).is_err() {
            return;
        }
    }
}

fn combat_data(second: u64, random: &mut XorShift) -> Value {
    const PARTY: [(&str, &str); 8] =
        [("YOU", "Pld"), ("Player A", "War"), ("Player B", "Whm"), ("Player C", "Sch"),
         ("Player D", "Mnk"), ("Player E", "Drg"), ("Player F", "Brd"), ("Player G", "Blm")];
    let duration = format!("{:02}:{:02}", second / 60, second % 60);
    let combatants: serde_json::Map<String, Value> = PARTY
        .iter()
        .enumerate()
        .map(|(i, (name, job))| {
            let dps = 8000.0 + i as f64 * 900.0 + random.unit() * 1000.0 - 500.0;
            let healer = matches!(*job, "Whm" | "Sch");
            let hps = if healer { 4000.0 + random.unit() * 800.0 } else { 0.0 };
            (name.to_string(), json!({
                "name": name, "Job": job, "duration": duration, "DURATION": second.to_string(),
                "damage": ((dps * second as f64) as u64).to_string(), "damage%": format!("{}%", 9 + i),
                "encdps": format!("{dps:.2}"), "ENCDPS": (dps as u64).to_string(),
                "enchps": format!("{hps:.2}"), "ENCHPS": (hps as u64).to_string(),
                "crithit%": format!("{}%", 20 + random.below(10)), "DirectHitPct": format!("{}%", 25 + random.below(15)),
                "CritDirectHitPct": format!("{}%", 4 + random.below(5)), "OverHealPct": format!("{}%", random.below(40)),
                "deaths": (random.below(30) == 0) as u8, "maxhit": format!("Skill-{}", 30_000 + random.below(40_000)),
                "swings": (second * 2).to_string(), "Last10DPS": format!("{:.0}", dps * (0.8 + random.unit() * 0.4)),
            }))
        })
        .collect();
    json!({
        "type": "CombatData",
        "isActive": "true",
        "Encounter": {
            "title": "Striking Dummy", "CurrentZoneName": "Middle La Noscea", "duration": duration,
            "DURATION": second.to_string(), "ENCDPS": "75000", "encdps": "75000.00",
        },
        "Combatant": combatants,
    })
}

/// Deterministic numbers for the combat data (no rand dependency; quality doesn't matter here).
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

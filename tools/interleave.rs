use crate::cli;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use wakformat::format::{FILE_HEADER, FILE_HEADER_SIZE, invalid, read_file_header, read_game};

pub fn run(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut args = args.into_iter().peekable();
    let mut inputs = Vec::new();
    let mut output = None;
    let mut overwrite = false;
    let mut shuffle = false;
    let mut progress = false;
    let mut threads = 1usize;
    let mut buffer_mb = 256usize;
    let mut seed = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" | "-i" => inputs.push(args.next().ok_or("missing input")?),
            "--output" | "-o" => output = Some(args.next().ok_or("missing output")?),
            "--allow-overwrite" => overwrite = cli::flag(&mut args),
            "--shuffle" => shuffle = cli::flag(&mut args),
            "--progress" => progress = cli::flag(&mut args),
            "--threads" => threads = args.next().ok_or("missing threads")?.parse()?,
            "--buffer-mb" => buffer_mb = args.next().ok_or("missing buffer size")?.parse()?,
            "--seed" => seed = Some(args.next().ok_or("missing seed")?.parse::<u64>()?),
            "--help" | "-h" | "help" => {
                println!("Usage: wakformat interleave <INPUT> [MORE INPUTS ...] [OPTIONS]

Interleave one or more .wf files into one output.

Options:
  -i, --input <PATH>          Alternative to positional inputs; repeat as needed
  -o, --output <PATH>         Output file
      --allow-overwrite      Replace an existing output file
      --shuffle              Shuffle games in bounded buffers before interleaving
      --threads <N>          Parallel input workers (default: 1)
      --buffer-mb <N>        Total shuffle buffer size in MiB (default: 256)
      --seed <N>             Reproducible random seed
      --progress             Emit machine-readable progress records
  -h, --help                 Show this help

Examples:
  wakformat interleave games.wf -o mixed.wf
  wakformat interleave a.wf b.wf c.wf -o mixed.wf");
                return Ok(());
            }
            _ if !arg.starts_with('-') => inputs.push(arg),
            _ => return Err(format!("unknown argument {arg}").into()),
        }
    }
    if inputs.is_empty() { return Err("missing input; usage: wakformat interleave <INPUT> [MORE INPUTS ...] [OPTIONS]".into()); }
    let output = output.unwrap_or_else(|| {
        if inputs.len() == 1 { Path::new(&inputs[0]).with_extension("interleaved.wf").to_string_lossy().into_owned() }
        else { "interleaved.wf".to_owned() }
    });
    if threads == 0 || threads > 512 || buffer_mb == 0 || buffer_mb > 65536 {
        return Err("invalid threads or buffer size".into());
    }
    let seed = seed.unwrap_or_else(|| fastrand::u64(..));
    let mut rng = fastrand::Rng::with_seed(seed);
    let original_inputs = inputs.clone();
    let mut temporary = None;
    if shuffle {
        let (dir, shuffled) = shuffle_inputs(&inputs, &output, threads, buffer_mb, seed, progress)?;
        temporary = Some(dir);
        inputs = shuffled;
    }
    let mut remaining = 0u64;
    let mut sections = Vec::new();
    let mut buffer = Vec::new();
    for input in &inputs {
        let path = Path::new(input);
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("wf")) {
            return Err(format!("input must end in .wf: {input}").into());
        }
        let file = File::open(path).map_err(|e| io::Error::new(e.kind(), format!("{input}: {e}")))?;
        let file_size = file.metadata()?.len();
        let mut reader = BufReader::with_capacity(8 * 1024 * 1024, file);
        read_file_header(&mut reader).map_err(|e| io::Error::new(e.kind(), format!("{input}: {e}")))?;
        let bytes = file_size.checked_sub(FILE_HEADER_SIZE as u64).ok_or_else(|| invalid("truncated file header"))?;
        remaining = remaining.checked_add(bytes).ok_or_else(|| invalid("combined input size overflows u64"))?;
        if inputs.len() > 1 {
            if bytes != 0 { sections.push((input, FILE_HEADER_SIZE as u64, bytes)); }
            continue;
        }
        let section_size = bytes.div_ceil(32).max(1);
        let mut start = FILE_HEADER_SIZE as u64;
        let mut offset = start;
        eprintln!("Scanning game boundaries in {input}");
        let mut last_report = Instant::now() - Duration::from_secs(2);
        while read_game(&mut reader, &mut buffer)? {
            offset = offset.checked_add(buffer.len() as u64).ok_or_else(|| invalid("file size overflows u64"))?;
            if progress && last_report.elapsed() >= Duration::from_secs(1) {
                eprintln!("MATTBENCH_PREP {{\"phase\":\"Scanning Wakformat games\",\"done\":{},\"total\":{bytes}}}", offset - FILE_HEADER_SIZE as u64);
                last_report = Instant::now();
            }
            if offset - start >= section_size {
                sections.push((input, start, offset - start));
                start = offset;
            }
        }
        if offset != file_size { return Err(invalid("file size changed while scanning").into()); }
        if offset > start { sections.push((input, start, offset - start)); }
    }
    let expected_size = remaining.checked_add(FILE_HEADER_SIZE as u64).ok_or_else(|| invalid("output size overflows u64"))?;
    let mut streams = Vec::new();
    for &(input, start, bytes) in &sections {
        let mut file = File::open(input)?;
        file.seek(SeekFrom::Start(start))?;
        streams.push((bytes, BufReader::with_capacity(1024 * 1024, file.take(bytes)), input));
    }
    let mut writer = BufWriter::with_capacity(8 * 1024 * 1024,
        cli::output(&output, &original_inputs, overwrite)?);
    writer.write_all(&FILE_HEADER)?;
    let mut games = 0u64;
    let initial = remaining;
    if initial == 0 { return Err("no Wakformat games remain".into()); }
    let mut last_report = Instant::now() - Duration::from_secs(2);
    while remaining != 0 {
        let mut choice = rng.u64(0..remaining);
        let mut index = 0;
        while choice >= streams[index].0 {
            choice -= streams[index].0;
            index += 1;
        }
        let (bytes, reader, input) = &mut streams[index];
        if !read_game(reader, &mut buffer).map_err(|e| io::Error::new(e.kind(), format!("{input}: {e}")))? {
            return Err(invalid(format!("{input}: unexpected end of section")).into());
        }
        let size = buffer.len() as u64;
        *bytes = bytes.checked_sub(size).ok_or_else(|| invalid("game crosses a section boundary"))?;
        writer.write_all(&buffer)?;
        remaining -= size;
        games += 1;
        if progress && last_report.elapsed() >= Duration::from_secs(1) {
            eprintln!("MATTBENCH_PREP {{\"phase\":\"Interleaving Wakformat games\",\"done\":{},\"total\":{},\"games\":{}}}", initial - remaining, initial, games);
            last_report = Instant::now();
        }
        if *bytes == 0 { streams.swap_remove(index); }
    }
    writer.flush()?;
    if writer.get_ref().metadata()?.len() != expected_size {
        return Err(invalid("output size does not match input data").into());
    }
    if progress { eprintln!("MATTBENCH_PREP {{\"phase\":\"Interleaving Wakformat games\",\"done\":{initial},\"total\":{initial},\"games\":{games}}}"); }
    eprintln!("interleaved {games} games from {} files ({} sections) into {output}", inputs.len(), sections.len());
    drop(streams);
    drop(temporary);
    Ok(())
}

struct TemporaryDirectory(PathBuf);

impl Drop for TemporaryDirectory {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn shuffle_inputs(inputs: &[String], output: &str, threads: usize, buffer_mb: usize, seed: u64, progress: bool) -> io::Result<(TemporaryDirectory, Vec<String>)> {
    let parent = Path::new(output).parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = loop {
        let path = parent.join(format!(".wakformat-{}-{:016x}", std::process::id(), fastrand::u64(..)));
        match std::fs::create_dir(&path) {
            Ok(()) => break TemporaryDirectory(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let workers = threads.min(inputs.len());
    let total = inputs.iter().try_fold(0u64, |sum, path| Ok::<_, io::Error>(sum + std::fs::metadata(path)?.len()))?;
    let bytes = AtomicU64::new(0);
    let budget = (buffer_mb * 1024 * 1024 / workers).max(1024 * 1024);
    let results = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for index in 0..workers {
            let lane = dir.0.join(format!("lane-{index}.wf"));
            let bytes = &bytes;
            handles.push(scope.spawn(move || -> io::Result<PathBuf> {
                let mut writer = BufWriter::with_capacity(1024 * 1024, File::create(&lane)?);
                writer.write_all(&FILE_HEADER)?;
                let mut rng = fastrand::Rng::with_seed(seed.wrapping_add(index as u64));
                let mut games: Vec<Vec<u8>> = Vec::new();
                let mut held = 0usize;
                let mut last = Instant::now();
                for path in inputs.iter().skip(index).step_by(workers) {
                    let mut reader = BufReader::with_capacity(1024 * 1024, File::open(path)?);
                    read_file_header(&mut reader)?;
                    bytes.fetch_add(FILE_HEADER_SIZE as u64, Ordering::Relaxed);
                    let mut game = Vec::new();
                    while read_game(&mut reader, &mut game)? {
                        held += game.len();
                        bytes.fetch_add(game.len() as u64, Ordering::Relaxed);
                        games.push(std::mem::take(&mut game));
                        if held >= budget {
                            rng.shuffle(&mut games);
                            for game in games.drain(..) { writer.write_all(&game)?; }
                            held = 0;
                        }
                        if progress && last.elapsed() >= Duration::from_secs(2) {
                            eprintln!("MATTBENCH_PREP {{\"phase\":\"Shuffling Wakformat games\",\"done\":{},\"total\":{total}}}", bytes.load(Ordering::Relaxed));
                            last = Instant::now();
                        }
                    }
                }
                rng.shuffle(&mut games);
                for game in games { writer.write_all(&game)?; }
                writer.flush()?;
                Ok(lane)
            }));
        }
        handles.into_iter().map(|handle| handle.join().map_err(|_| io::Error::other("shuffle worker panicked"))?).collect::<io::Result<Vec<_>>>()
    })?;
    if progress { eprintln!("MATTBENCH_PREP {{\"phase\":\"Shuffling Wakformat games\",\"done\":{total},\"total\":{total}}}"); }
    Ok((dir, results.into_iter().map(|path| path.to_string_lossy().into_owned()).collect()))
}

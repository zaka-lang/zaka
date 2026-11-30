//! The world of a REPL chunk: the terminal, with each line read from standard
//! input kept, so a run again of the session reads the same lines.

use std::io;
use std::sync::Arc;
use std::sync::Mutex;

use zaka_host::Ran;
use zaka_host::TermWorld;
use zaka_host::World;
use zakac_rust_sugars::do_if;

/// The terminal world, keeping each line standard input gives. A clone keeps
/// into the same text.
#[derive(Debug, Clone, Default)]
pub struct Recorder
{
    /// The lines read so far, each with its line break.
    pub lines: Arc<Mutex<String>>,
}

impl World for Recorder
{
    fn read_line(&mut self) -> io::Result<Option<String>>
    {
        let line = TermWorld.read_line()?;
        let mut lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        do_if!(let Some(l) = &line, lines.push_str(&format!("{l}\n")));
        Ok(line)
    }

    fn read_file(&mut self, path: &str) -> io::Result<String>
    {
        TermWorld.read_file(path)
    }

    fn write_file(&mut self, path: &str, data: &str) -> io::Result<()>
    {
        TermWorld.write_file(path, data)
    }

    fn append_file(&mut self, path: &str, data: &str) -> io::Result<()>
    {
        TermWorld.append_file(path, data)
    }

    fn remove(&mut self, path: &str) -> io::Result<()> { TermWorld.remove(path) }

    fn make_folder(&mut self, path: &str) -> io::Result<()>
    {
        TermWorld.make_folder(path)
    }

    fn list_folder(&mut self, path: &str) -> io::Result<Vec<String>>
    {
        TermWorld.list_folder(path)
    }

    fn path_kind(&mut self, path: &str) -> io::Result<u32> { TermWorld.path_kind(path) }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>
    {
        TermWorld.rename(from, to)
    }

    fn read_env(&mut self, name: &str) -> io::Result<Option<String>>
    {
        TermWorld.read_env(name)
    }

    fn run_program(&mut self, program: &str, args: &[String]) -> io::Result<Ran>
    {
        TermWorld.run_program(program, args)
    }

    fn now_ms(&mut self) -> u64 { TermWorld.now_ms() }

    fn unix_ms(&mut self) -> i64 { TermWorld.unix_ms() }

    fn random_seed(&mut self) -> i64 { TermWorld.random_seed() }

    fn sleep_ms(&mut self, ms: u64) { TermWorld.sleep_ms(ms) }

    fn boxed(&self) -> Box<dyn World> { Box::new(self.clone()) }
}

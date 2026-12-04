use std::{
    any::Any,
    io::{self, Read, Write},
    path::Path,
    sync::{Arc, Mutex},
};

use crate::fungi::shell::tools;
use brush_core::{
    Shell, ShellExtensions,
    openfiles::{OpenFile, Stream},
    parser::ast::{
        Command, CommandPrefixOrSuffixItem as Item, IoFileRedirectKind as Kind, IoRedirect,
    },
};

// Brush still expands, redirects and executes both stages. Only a resolved,
// literal catalog consumer can start reading before Brush runs its producer.
pub(crate) fn pipe(
    shell: &Shell<impl ShellExtensions>,
    consumer: &Command,
) -> io::Result<Option<(OpenFile, OpenFile)>> {
    let Command::Simple(cmd) = consumer else {
        return Ok(None);
    };
    let (Some(name), None) = (&cmd.word_or_name, &cmd.prefix) else {
        return Ok(None);
    };
    let name = name.value.as_str();
    if shell.funcs().get(name).is_some()
        || shell.aliases().contains_key(name)
        || shell.builtins().get(name).is_some()
    {
        return Ok(None);
    }
    let program = format!("/catalog/{name}");
    if shell.program_location_cache().get(name).as_deref() != Some(Path::new(&program)) {
        return Ok(None);
    }
    let mut args = Vec::new();
    for item in cmd.suffix.iter().flat_map(|s| &s.0) {
        match item {
            Item::Word(w) => args.push(w.value.as_str()),
            Item::IoRedirect(IoRedirect::File(
                None,
                Kind::Write | Kind::Append | Kind::Clobber,
                _,
            )) => {}
            _ => return Ok(None),
        }
    }
    if !tools::catalog()
        .iter()
        .any(|(tool, argv)| tool == name && argv == &args)
    {
        return Ok(None);
    }
    let task = Arc::new(Task {
        program,
        args: args.into_iter().map(String::from).collect(),
        id: Mutex::new(None),
    });
    Ok(Some((
        OpenFile::Stream(Box::new(Reader(task.clone()))),
        OpenFile::Stream(Box::new(Writer(task))),
    )))
}

struct Task {
    program: String,
    args: Vec<String>,
    id: Mutex<Option<u32>>,
}

impl Task {
    fn id(&self) -> io::Result<u32> {
        let mut slot = self.id.lock().unwrap();
        if let Some(id) = *slot {
            return Ok(id);
        }
        let id = tools::start(&self.program, &self.args).map_err(io::Error::other)?;
        *slot = Some(id);
        Ok(id)
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        if let Some(id) = self.id.get_mut().unwrap().take() {
            tools::abort(id)
        }
    }
}

#[derive(Clone)]
struct Reader(Arc<Task>);
#[derive(Clone)]
struct Writer(Arc<Task>);

pub(crate) fn consumer(
    input: Option<&OpenFile>,
    program: &str,
    args: &[String],
) -> io::Result<Option<u32>> {
    if let Some(OpenFile::Stream(stream)) = input
        && let Some(reader) = (stream.as_ref() as &dyn Any).downcast_ref::<Reader>()
    {
        let task = &reader.0;
        if task.program != program || task.args != args {
            return Err(io::Error::other(
                "pipeline consumer changed during expansion",
            ));
        }
        let id = task.id()?;
        task.id.lock().unwrap().take();
        return Ok(Some(id));
    }
    Ok(None)
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let chunk = &buf[..buf.len().min(4096)];
        if tools::write_input(self.0.id()?, chunk).map_err(io::Error::other)? {
            Ok(chunk.len())
        } else {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Read for Writer {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
impl Read for Reader {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
impl Write for Reader {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Stream for Writer {
    fn clone_box(&self) -> Box<dyn Stream> {
        Box::new(self.clone())
    }
}
impl Stream for Reader {
    fn clone_box(&self) -> Box<dyn Stream> {
        Box::new(self.clone())
    }
}

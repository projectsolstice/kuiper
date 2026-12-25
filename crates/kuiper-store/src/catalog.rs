use crate::fetch::Fetcher;
use crate::{Error, Result, store_name};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek};
use std::path::Path;

pub const DEFAULT_URL: &str =
    "https://github.com/projectsolstice/kuiper/releases/download/catalog-latest/catalog.json.zst";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Package {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "mainProgram")]
    pub main_program: Option<String>,
    #[serde(default)]
    pub bin: Vec<String>,
    pub paths: Vec<String>,
    #[serde(default)]
    pub dev: Option<String>,
}

impl Package {
    pub fn outputs(&self) -> impl Iterator<Item = &String> {
        self.paths.iter().chain(&self.dev)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Catalog(pub BTreeMap<String, Package>);

impl Catalog {
    pub fn load(path: &Path) -> Result<Self> {
        Self::decode(File::open(path)?)
    }

    fn decode(input: impl Read) -> Result<Self> {
        let decoder = zstd::stream::read::Decoder::new(input)?;
        let catalog: Self = serde_json::from_reader(BufReader::new(decoder))?;
        for (attr, package) in &catalog.0 {
            if package.paths.is_empty() {
                return Err(Error::Invalid(format!("{attr} has no runtime outputs")));
            }
            for path in package.outputs() {
                store_name(path)?;
            }
        }
        Ok(catalog)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let mut writer = zstd::stream::write::Encoder::new(file.as_file_mut(), 3)?;
        serde_json::to_writer(&mut writer, self)?;
        writer.finish()?;
        file.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn refresh(fetcher: &impl Fetcher, url: &str, path: Option<&Path>) -> Result<Self> {
        let mut response = fetcher.get(url)?;
        let Some(path) = path else {
            return Self::decode(response);
        };
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        std::io::copy(&mut response, file.as_file_mut())?;
        file.as_file_mut().rewind()?;
        let catalog = Self::decode(file.as_file_mut())?;
        file.persist(path).map_err(|e| e.error)?;
        Ok(catalog)
    }

    pub fn resolve(&self, name: &str) -> Result<(&str, &Package)> {
        if let Some((attr, package)) = self.0.get_key_value(name) {
            return Ok((attr, package));
        }
        for main in [true, false] {
            let mut matches = self.0.iter().filter(|(_, package)| {
                if main {
                    package.main_program.as_deref() == Some(name)
                } else {
                    package.bin.iter().any(|bin| bin == name)
                }
            });
            if let Some((attr, package)) = matches.next() {
                let extras: Vec<_> = matches.map(|(attr, _)| attr.as_str()).collect();
                if extras.is_empty() {
                    return Ok((attr, package));
                }
                return Err(Error::Invalid(format!(
                    "{name} is ambiguous. Use an attribute: {attr}, {}",
                    extras.join(", ")
                )));
            }
        }
        Err(Error::NotFound(format!("no package matches {name:?}")))
    }

    pub fn search<'a>(&'a self, query: &str) -> impl Iterator<Item = (&'a String, &'a Package)> {
        let query = query.to_lowercase();
        self.0.iter().filter(move |(attr, package)| {
            std::iter::once(attr.as_str())
                .chain([package.description.as_str()])
                .chain(package.main_program.as_deref())
                .chain(package.bin.iter().map(String::as_str))
                .any(|field| field.to_lowercase().contains(&query))
        })
    }

    pub fn suggest(&self, query: &str) -> Option<&str> {
        let q = query.to_ascii_lowercase();
        let max_dist = (q.len() / 3).clamp(1, 3);
        self.0
            .keys()
            .filter_map(|attr| {
                let d = edit_distance(&q, &attr.to_ascii_lowercase());
                (d <= max_dist).then_some((d, attr.as_str()))
            })
            .min_by_key(|(d, attr)| (*d, attr.len()))
            .map(|(_, attr)| attr)
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0; b_chars.len() + 1];
    for (i, ac) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

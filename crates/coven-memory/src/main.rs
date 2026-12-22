//! coven-memory CLI — archival memory for Coven familiars
//!
//! Commands:
//!   ingest  <path> --familiar <name>   Ingest a file or directory
//!   search  <query> [--familiar <name>] [--k <n>]  Semantic search
//!   status                             Index stats
//!   compare --owner <dir> --copy <dir> Compare one approved source on an offline copy

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::path::PathBuf;

use coven_memory::{
    db::MetaDb,
    default_db_path, default_index_path,
    embed::Embedder,
    index::VecIndex,
    ingest::{ingest_dir, ingest_file},
    rebuild::rebuild_index,
    MemoryDoc,
};

#[derive(Parser)]
#[command(
    name = "coven-memory",
    about = "Archival memory layer for Coven familiars"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
    /// Path to vector index (default: ~/.coven/memory/archival.tvim)
    #[arg(long, global = true)]
    index: Option<PathBuf>,
    /// Path to SQLite metadata db (default: ~/.coven/memory/archival.sqlite3)
    #[arg(long, global = true)]
    db: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Compare one approved source to a disposable offline snapshot (Unix).
    Compare {
        /// Private directory containing the owner's scope.json and current.txt
        #[arg(long)]
        owner: PathBuf,
        /// Separate private directory containing only the selected snapshot.sqlite3
        #[arg(long)]
        copy: PathBuf,
    },
    /// Ingest a file or directory into archival memory
    Ingest {
        /// Path to file or directory
        path: PathBuf,
        /// Familiar this memory belongs to (e.g. sage, echo, coven)
        #[arg(long, default_value = "coven")]
        familiar: String,
    },
    /// Search archival memory
    Search {
        /// Natural language query
        query: String,
        /// Restrict results to a specific familiar
        #[arg(long)]
        familiar: Option<String>,
        /// Number of results (default: 5)
        #[arg(short, long, default_value_t = 5)]
        k: usize,
    },
    /// Show index stats
    Status,
    /// Re-embed persisted chunks into a NEW index, preserving the old index and DB
    Rebuild {
        /// New destination; existing files are refused. Use --index with this file afterward
        #[arg(long)]
        output: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Cmd::Compare { owner, copy } = &cli.command {
        // Never open the regular store. Its normal open initializes schema and permissions.
        if cli.index.is_none() && cli.db.is_none() {
            if let Some(report) = coven_memory::ingest::comparison::compare(owner, copy) {
                println!("{report}");
                return Ok(());
            }
        }
        anyhow::bail!("archival comparison unavailable");
    }

    let index_path = cli.index.unwrap_or_else(default_index_path);
    let db_path = cli.db.unwrap_or_else(default_db_path);

    let db = MetaDb::open(&db_path)?;
    if let Cmd::Rebuild { output } = &cli.command {
        // Rebuilding must work even when the old index format cannot be loaded.
        let mut embedder = None;
        let count = rebuild_index(&db, output, |texts| {
            if embedder.is_none() {
                eprintln!("⟳  Initialising embedder (downloads model on first run)…");
                embedder = Some(Embedder::new()?);
            }
            embedder
                .as_mut()
                .expect("embedder is initialized")
                .embed_batch(&texts.iter().map(String::as_str).collect::<Vec<_>>())
        })?;
        println!("✓  Rebuilt {count} vectors in {}. Use --index with this file; the old index is preserved.", output.display());
        return Ok(());
    }
    let mut index = VecIndex::open(&index_path)?;

    match cli.command {
        Cmd::Ingest { path, familiar } => {
            eprintln!("⟳  Initialising embedder (downloads model on first run)…");
            let mut embedder = Embedder::new()?;

            if path.is_dir() {
                eprintln!("⟳  Ingesting directory: {}", path.display());
                let (files, chunks) = ingest_dir(&path, &familiar, &db, &mut index, &mut embedder)?;
                index.save()?;
                println!(
                    "✓  Ingested {files} new files ({chunks} chunks) for familiar '{familiar}'"
                );
            } else {
                eprintln!("⟳  Ingesting file: {}", path.display());
                let n = ingest_file(&path, &familiar, &db, &mut index, &mut embedder)?;
                index.save()?;
                println!(
                    "✓  Ingested {n} new chunks from {} for familiar '{familiar}'",
                    path.display()
                );
            }
        }

        Cmd::Search { query, familiar, k } => {
            eprintln!("⟳  Initialising embedder…");
            let mut embedder = Embedder::new()?;

            let q_vec = embedder.embed_query(&query)?;

            let (scores, ids) = if let Some(ref fam) = familiar {
                let allowlist = db.ids_for_familiar(fam)?;
                if allowlist.is_empty() {
                    println!("No documents found for familiar '{fam}'");
                    return Ok(());
                }
                index.search_filtered(&q_vec, k, &allowlist)?
            } else {
                index.search(&q_vec, k)?
            };

            if ids.is_empty() {
                println!("No results.");
                return Ok(());
            }

            let docs = db.get_many(&ids)?;

            println!("\n── Archival Memory Search ──────────────────────────");
            println!("  Query: {query}");
            if let Some(f) = &familiar {
                println!("  Familiar: {f}");
            }
            println!("────────────────────────────────────────────────────\n");

            for (doc, score) in ranked_documents(&docs, &ids, &scores) {
                let short_path = doc.path.replace(
                    &dirs_next::home_dir()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                    "~",
                );
                println!("  [{score:.3}] {short_path}  (familiar: {})", doc.familiar);
                println!("  {}\n", truncate(&doc.chunk, 280));
            }
        }

        Cmd::Status => {
            let total = db.count()?;
            let indexed = index.len();
            println!("── coven-memory status ─────────────────────────────");
            println!("  Index:    {}", index_path.display());
            println!("  DB:       {}", db_path.display());
            println!("  Docs:     {total} chunks in db");
            println!("  Indexed:  {indexed} vectors in turbovec");
            println!("────────────────────────────────────────────────────");
        }
        Cmd::Rebuild { .. } | Cmd::Compare { .. } => {
            unreachable!("handled before opening the index")
        }
    }

    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    let mut s = s.replace('\n', " ");
    if s.len() > max {
        s.truncate(max);
        s.push('…');
    }
    s
}

fn ranked_documents<'a>(
    docs: &'a [MemoryDoc],
    ids: &'a [u64],
    scores: &'a [f32],
) -> impl Iterator<Item = (&'a MemoryDoc, f32)> {
    let by_id: HashMap<_, _> = docs.iter().map(|doc| (doc.id, doc)).collect();
    ids.iter()
        .zip(scores)
        .filter_map(move |(id, &score)| by_id.get(id).map(|&doc| (doc, score)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(id: u64) -> MemoryDoc {
        MemoryDoc {
            id,
            path: String::new(),
            familiar: String::new(),
            chunk: String::new(),
            chunk_offset: 0,
            content_hash: String::new(),
            ingested_at: 0,
        }
    }

    fn pairs(ids: &[u64], scores: &[f32]) -> Vec<(u64, f32)> {
        let docs = [document(1), document(2)];
        ranked_documents(&docs, ids, scores)
            .map(|(doc, score)| (doc.id, score))
            .collect()
    }

    #[test]
    fn reversed_rank_keeps_each_documents_score() {
        assert_eq!(pairs(&[2, 1], &[0.98, 0.50]), [(2, 0.98), (1, 0.50)]);
    }

    #[test]
    fn missing_middle_id_does_not_shift_later_scores() {
        assert_eq!(
            pairs(&[2, 9, 1], &[0.98, 0.75, 0.50]),
            [(2, 0.98), (1, 0.50)]
        );
    }
}

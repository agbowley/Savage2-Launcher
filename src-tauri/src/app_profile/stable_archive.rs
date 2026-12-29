//! Exact-byte delta for the stable launcher's official resource ZIP.
//! This is an optimization, not a new trust root: the existing snapshot manifest
//! authorizes the complete archive SHA-256. Never extract member names to disk.
use crate::utils::{download_read, CancelToken};
use reqwest::{header::{ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH,
    CONTENT_RANGE, ETAG, IF_MATCH, RANGE}, Client, StatusCode};
use sha2::{Digest, Sha256};
use futures_util::StreamExt;
use std::{collections::{HashMap, HashSet}, fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write}, path::Path, sync::Mutex, time::{Duration, Instant}};

const EOCD: usize = 22;
const LOCAL: usize = 30;
const CENTRAL: usize = 46;
const MAX_CENTRAL: u64 = 8 << 20;
const MAX_RECORD: u64 = 8 << 20;
const MAX_MISSING: u64 = 64 << 20;
const MAX_REQUESTS: usize = 512;
const RANGES_AT_ONCE: usize = 4;
// Batch adjacent source reads and output writes while keeping only bounded memory.
// The 256 KiB copy chunks still provide cancellation and local progress points.
const COPY_BUFFER: usize = 4 << 20;
const COPY_CHUNK: usize = 256 << 10;
const ARCHIVE: &str = "game/resources0.s2z";

type ResultT<T> = Result<T, String>;

fn invalid(message: &str) -> String { format!("Archive delta unavailable: {message}") }
fn check(test: bool, message: &str) -> ResultT<()> {
    if test { Ok(()) } else { Err(invalid(message)) }
}
fn io<T>(r: std::io::Result<T>) -> ResultT<T> {
    r.map_err(|_| invalid("local archive I/O"))
}
fn cancelled(cancel: &CancelToken) -> ResultT<()> {
    if cancel.is_cancelled() { Err("CANCELLED".into()) } else { Ok(()) }
}
fn u16at(b: &[u8], i: usize) -> u16 { u16::from_le_bytes(b[i..i+2].try_into().unwrap()) }
fn u32at(b: &[u8], i: usize) -> u32 { u32::from_le_bytes(b[i..i+4].try_into().unwrap()) }

/// Only the already pinned official stable archive; no mutable /latest alias,
/// beta/legacy/custom endpoint, query, scheme change or other game file.
pub(super) fn target_url(manifest: &str, rel_path: &str) -> Option<String> {
    if rel_path != ARCHIVE { return None; }
    let rest = manifest.strip_prefix("https://masterserver1.talesofnewerth.com/")?;
    let snapshot = rest.strip_prefix("wb6/i686/releases/latest/")
        .or_else(|| rest.strip_prefix("lr1/x86_64/releases/latest/"))?
        .strip_suffix("/manifest.json")?;
    let (id, attempt) = snapshot.split_once('-')?;
    if [id, attempt].iter().any(|x| x.is_empty() || x.len() > 20 ||
        x.starts_with('0') || !x.bytes().all(|v| v.is_ascii_digit())) { return None; }
    Some(format!("{}files/{ARCHIVE}", manifest.strip_suffix("manifest.json")?))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    name: Vec<u8>, needed: u16, flags: u16, method: u16, time: u16,
    date: u16, crc: u32, compressed: u32, original: u32, offset: u64,
}
impl Record {
    fn header_size(&self) -> u64 { LOCAL as u64 + self.name.len() as u64 }
    fn len(&self) -> u64 { self.header_size() + u64::from(self.compressed) }
    fn matches(&self, other: &Self) -> bool {
        self.name == other.name && self.needed == other.needed &&
        self.flags == other.flags && self.method == other.method &&
        self.time == other.time && self.date == other.date && self.crc == other.crc &&
        self.compressed == other.compressed && self.original == other.original
    }
    fn header(&self, raw: &[u8]) -> ResultT<()> {
        check(raw.len() as u64 == self.header_size() && raw.len() >= LOCAL, "local header length")?;
        check(raw.starts_with(b"PK\x03\x04") && u16at(raw,4)==self.needed &&
            u16at(raw,6)==self.flags && u16at(raw,8)==self.method &&
            u16at(raw,10)==self.time && u16at(raw,12)==self.date &&
            u32at(raw,14)==self.crc && u32at(raw,18)==self.compressed &&
            u32at(raw,22)==self.original && u16at(raw,26) as usize==self.name.len() &&
            u16at(raw,28)==0 && raw[LOCAL..]==self.name, "local header mismatch")
    }
}

#[derive(Debug)]
struct Tail { start: u64, size: u64, count: usize }
fn tail(body: &[u8], total: u64) -> ResultT<Tail> {
    // K2 emits plain ZIP32, no comments, multi-disk records or ZIP64.
    check(total >= EOCD as u64 && total < u64::from(u32::MAX) &&
        body.len()==EOCD && body.starts_with(b"PK\x05\x06"), "ZIP32 end record")?;
    let count=u16at(body,10) as usize;
    let size=u64::from(u32at(body,12));
    let start=u64::from(u32at(body,16));
    check(u16at(body,4)==0 && u16at(body,6)==0 && u16at(body,8) as usize==count &&
        count>0 && count<65535 && u16at(body,20)==0 && size>0 &&
        size<=MAX_CENTRAL && start.checked_add(size)==Some(total-EOCD as u64),
        "unsupported ZIP directory")?;
    Ok(Tail{start,size,count})
}
fn directory(bytes: &[u8], spec: &Tail) -> ResultT<Vec<Record>> {
    check(bytes.len() as u64==spec.size, "directory length")?;
    let mut records=Vec::with_capacity(spec.count);
    let mut names=HashSet::new();
    let mut pos=0usize;
    while pos<bytes.len() {
        check(records.len()<spec.count && bytes.len()-pos>=CENTRAL, "directory cardinality")?;
        let r=&bytes[pos..];
        let n=u16at(r,28) as usize;
        let flags=u16at(r,8); let method=u16at(r,10); let needed=u16at(r,6);
        let compressed=u32at(r,20); let original=u32at(r,24);
        // No local or central extra fields, comments, data descriptors, encrypted
        // members, ZIP64 or non-contiguous records. Unknown ZIPs use full download.
        check(r.starts_with(b"PK\x01\x02") && n>0 && n<=1024 && n<=r.len()-CENTRAL &&
            u16at(r,30)==0 && u16at(r,32)==0 && u16at(r,34)==0 &&
            flags & !0x0800==0 && (method==0 || method==8) && needed<=20 &&
            compressed!=u32::MAX && original!=u32::MAX && (method!=0 || compressed==original),
            "unsupported ZIP member")?;
        let name=r[CENTRAL..CENTRAL+n].to_vec();
        check(!name.contains(&0) && !name.ends_with(b"/") &&
              names.insert(name.clone()), "invalid or duplicate ZIP member")?;
        records.push(Record{name,needed,flags,method,time:u16at(r,12),date:u16at(r,14),
            crc:u32at(r,16),compressed,original,offset:u64::from(u32at(r,42))});
        pos+=CENTRAL+n;
    }
    check(records.len()==spec.count, "directory entry count")?;
    records.sort_unstable_by_key(|r|r.offset);
    let mut end=0u64;
    for r in &records {
        check(r.offset==end, "overlapping or gapped ZIP member")?;
        end=r.offset.checked_add(r.len()).ok_or_else(||invalid("member overflow"))?;
        check(end<=spec.start, "ZIP member extends into directory")?;
    }
    check(end==spec.start, "ZIP payload length")?;
    Ok(records)
}
fn read_at(file: &mut File, offset: u64, n: usize) -> ResultT<Vec<u8>> {
    io(file.seek(SeekFrom::Start(offset)))?;
    let mut data=vec![0;n]; io(file.read_exact(&mut data))?; Ok(data)
}
fn regular_file(path: &Path) -> ResultT<File> {
    let before=io(fs::symlink_metadata(path))?;
    check(before.is_file() && !before.is_symlink(), "not a regular local archive")?;
    let mut opts=OpenOptions::new(); opts.read(true);
    #[cfg(target_os="linux")]
    { use std::os::unix::fs::OpenOptionsExt; opts.custom_flags(libc::O_NOFOLLOW); }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{OpenOptionsExt,MetadataExt};
        check(before.file_attributes() & 0x400 == 0, "local reparse point")?;
        opts.custom_flags(0x00200000).share_mode(1); // OPEN_REPARSE_POINT, read shares only
    }
    let file=io(opts.open(path))?;
    let after=io(file.metadata())?;
    check(after.is_file() && after.len()==before.len(), "local archive identity changed")?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        check(after.file_attributes() & 0x400 == 0, "local reparse point")?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        check(before.dev()==after.dev() && before.ino()==after.ino(), "local archive identity changed")?;
    }
    Ok(file)
}
fn local_records(file: &mut File) -> ResultT<(Vec<Record>,Vec<u8>,Vec<u8>)> {
    let total=io(file.metadata())?.len();
    check(total>=EOCD as u64, "local archive too small")?;
    let end=read_at(file,total-EOCD as u64,EOCD)?;
    let spec=tail(&end,total)?;
    let central=read_at(file,spec.start,spec.size as usize)?;
    Ok((directory(&central,&spec)?,central,end))
}

#[derive(Clone)]
struct RangeReader { client: Client, url: String, total: u64, etag: Option<reqwest::header::HeaderValue> }
impl RangeReader {
    async fn get(&mut self, start:u64, len:u64, cancel:&CancelToken,
        received:&mut u64, report:&mut impl FnMut(u64)->ResultT<()>) -> ResultT<Vec<u8>> {
        cancelled(cancel)?;
        let end=start.checked_add(len).ok_or_else(||invalid("range overflow"))?;
        check(len>0 && len<=MAX_RECORD && end<=self.total, "range bounds")?;
        let mut req=self.client.get(&self.url).header(ACCEPT_ENCODING,"identity")
            .header(CACHE_CONTROL,"no-cache").header(RANGE,format!("bytes={start}-{}",end-1));
        if let Some(etag)=&self.etag { req=req.header(IF_MATCH,etag.clone()); }
        let mut resp=download_read(Some(cancel),req.send()).await?;
        // Never consume a full 200 response or redirected/encoded content.
        check(resp.status()==StatusCode::PARTIAL_CONTENT && resp.url().as_str()==self.url &&
            resp.headers().get_all(CONTENT_RANGE).iter().count()==1 &&
            resp.headers().get_all(CONTENT_LENGTH).iter().count()==1 &&
            resp.headers().get_all(ETAG).iter().count()==1 &&
            resp.headers().get_all(CONTENT_ENCODING).iter().count()<=1 &&
            resp.headers().get(CONTENT_ENCODING).map_or(true,|v|v.as_bytes().eq_ignore_ascii_case(b"identity")) &&
            resp.headers().get(CONTENT_RANGE).and_then(|v|v.to_str().ok())==
                Some(format!("bytes {start}-{}/{total}",end-1,total=self.total).as_str()) &&
            resp.headers().get(CONTENT_LENGTH).and_then(|v|v.to_str().ok()).and_then(|v|v.parse::<u64>().ok())==Some(len),
            "invalid HTTP range")?;
        let etag=resp.headers().get(ETAG).ok_or_else(||invalid("missing range validator"))?;
        let tag=etag.as_bytes();
        check(tag.len()>=2 && tag.len()<=256 && tag[0]==b'"' && tag[tag.len()-1]==b'"' &&
            !tag[1..tag.len()-1].contains(&b'"') && self.etag.as_ref().map_or(true,|old|old==etag),
            "weak or changed range validator")?;
        self.etag=Some(etag.clone());
        let mut data=Vec::with_capacity(len as usize);
        while let Some(chunk)=download_read(Some(cancel),resp.chunk()).await? {
            *received=received.checked_add(chunk.len() as u64).ok_or_else(||invalid("received overflow"))?;
            report(*received)?;
            check(data.len().checked_add(chunk.len()).is_some_and(|n|n as u64<=len),"oversized range body")?;
            data.extend_from_slice(&chunk);
        }
        check(data.len() as u64==len,"short range body")?;
        Ok(data)
    }
}

// Keep already received metadata/payload in the same cumulative counter when
// a failed delta is replaced by a full download. The unspent estimate is removed.
pub(super) fn fallback_total(total:u64, planned:u64, before:u64, received:u64, whole:u64)->ResultT<u64>{
    let spent=received.checked_sub(before).ok_or_else(||invalid("fallback counter regressed"))?;
    total.checked_sub(planned).and_then(|n|n.checked_add(spent))
        .and_then(|n|n.checked_add(whole)).ok_or_else(||invalid("fallback size overflow"))
}

pub(super) struct Plan {
    remote: RangeReader,
    local: File,
    records: Vec<Record>,
    reuse: Vec<Option<u64>>,
    central: Vec<u8>,
    end: Vec<u8>,
    missing: u64,
}
impl Plan {
    pub(super) fn network_bytes(&self)->u64 { self.missing }

    async fn prepare_with_client(client:Client,url:String,path:&Path,total:u64,cancel:&CancelToken,
        received:&mut u64) -> ResultT<Self> {
        let started=Instant::now();
        let before=*received;
        let mut local=regular_file(path)?;
        let local_bytes=io(local.metadata())?.len();
        let (old,old_central,old_end)=local_records(&mut local)?;
        check(total>=EOCD as u64 && total<u64::from(u32::MAX),"target size")?;
        let mut remote=RangeReader{client,url,total,etag:None};
        let end=remote.get(total-EOCD as u64,EOCD as u64,cancel,received,&mut |_|Ok(())).await?;
        let spec=tail(&end,total)?;
        let central=remote.get(spec.start,spec.size,cancel,received,&mut |_|Ok(())).await?;
        let records=directory(&central,&spec)?;
        // Called only for a file already proved different by size or SHA.
        // The same size and byte-identical directory and ending mean reuse
        // would just reproduce the same damaged/noncanonical local payload.
        // Repair it directly rather than guaranteeing a late full fallback.
        check(local_bytes!=total || old_central!=central || old_end!=end,
            "identical archive layout but local file needs repair")?;
        let lookup:HashMap<&[u8],&Record>=old.iter().map(|r|(r.name.as_slice(),r)).collect();
        let mut reuse=Vec::with_capacity(records.len());
        let mut missing=0u64; let mut requests=0usize;
        for r in &records {
            cancelled(cancel)?;
            if let Some(prior)=lookup.get(r.name.as_slice()).filter(|prior|r.matches(prior)) {
                // The matching central directories nominate a candidate only.
                // Validate its actual local header in the buffered copy pass below,
                // rather than doing thousands of separate tiny reads here.
                reuse.push(Some(prior.offset));
            } else {
                missing=missing.checked_add(r.len()).ok_or_else(||invalid("missing sizes"))?;
                requests+=1; reuse.push(None);
                check(r.len()<=MAX_RECORD && missing<=MAX_MISSING && requests<=MAX_REQUESTS,"delta budget")?;
            }
        }
        check(missing.checked_add(central.len() as u64+EOCD as u64).is_some_and(|x|x<total),
            "no transfer saving")?;
        log::info!("[archive_delta] planned local_bytes={} target_bytes={} reused_records={} missing_records={} metadata_bytes={} planned_range_bytes={} elapsed_ms={}",
            local_bytes,total,records.len()-requests,requests,*received-before,missing,started.elapsed().as_millis());
        Ok(Self{remote,local,records,reuse,central,end,missing})
    }
    pub(super) async fn prepare(manifest:&str,rel_path:&str,path:&Path,total:u64,cancel:&CancelToken,
        received:&mut u64)->ResultT<Self>{
        let url=target_url(manifest,rel_path).ok_or_else(||invalid("not a stable pinned resource archive"))?;
        let client=Client::builder().redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15)).read_timeout(Duration::from_secs(30))
            .user_agent("Savage2-Updater/1.0").build().map_err(|_|invalid("range client"))?;
        Self::prepare_with_client(client,url,path,total,cancel,received).await
    }

    /// Download missing records first. Local rebuilding then does no network
    /// transfer; counters stay cumulative and never claim disk bytes as network bytes.
    pub(super) async fn apply(mut self, staged:&Path, expected_sha256:&str, cancel:&CancelToken,
        received:&mut u64, mut transfer:impl FnMut(u64)+Send,
        mut local_work:impl FnMut(&'static str,u64,u64,u64))->ResultT<()>{
        let fetch_started=Instant::now();
        let before=*received;
        // Both metadata GETs have already established this exact strong ETag.
        // Each request inherits it; no worker can choose a new representation.
        check(self.remote.etag.is_some(),"missing range validator")?;
        let progress=Mutex::new((*received,&mut transfer));
        let mut bodies=HashMap::new();
        let outcome:ResultT<()>={
            // Own the bounded record metadata across the async futures;
            // borrowed iterator closures do not satisfy async_trait's Send lifetimes.
            let mut missing=Vec::new();
            for (r,prior) in self.records.iter().zip(&self.reuse) {
                if prior.is_none(){missing.push(r.clone());}
            }
            let mut running=futures_util::stream::iter(missing).map(|r:Record|{
                let mut remote=self.remote.clone();
                let progress=&progress;
                async move {
                    let mut wire_bytes=0u64;
                    let mut reported=0u64;
                    let data=remote.get(r.offset,r.len(),cancel,&mut wire_bytes,&mut |now|{
                        // Each request reports its own count; aggregate only its
                        // newly received bytes, in actual completion/chunk order.
                        let increment=now.checked_sub(reported).ok_or_else(||invalid("range progress regressed"))?;
                        reported=now;
                        let mut p=progress.lock().map_err(|_|invalid("range progress unavailable"))?;
                        let next=p.0.checked_add(increment).ok_or_else(||invalid("received overflow"))?;
                        p.0=next;
                        (p.1)(next);
                        Ok(())
                    }).await?;
                    r.header(&data[..r.header_size() as usize])?;
                    Ok::<_,String>((r.offset,data))
                }
            }).buffer_unordered(RANGES_AT_ONCE);
            // No detached tasks: returning on the first error drops all active
            // futures. Any chunks already counted remain spent transfer bytes.
            loop {
                match running.next().await {
                    Some(Ok((offset,data)))=>{bodies.insert(offset,data);},
                    Some(Err(e))=>break Err(e),
                    None=>break Ok(()),
                }
            }
        };
        *received=progress.into_inner().map_err(|_|invalid("range progress unavailable"))?.0;
        if let Err(e)=outcome {
            log::warn!("[archive_delta] range fetch closed spent_bytes={} elapsed_ms={} reason={}",
                *received-before,fetch_started.elapsed().as_millis(),e);
            return Err(e);
        }
        check(*received-before==self.missing,"range byte accounting")?;
        log::info!("[archive_delta] ranges fetched records={} bytes={} elapsed_ms={}",
            bodies.len(),*received-before,fetch_started.elapsed().as_millis());
        cancelled(cancel)?;
        let copying_started=Instant::now();
        let file=io(OpenOptions::new().write(true).truncate(true).open(staged))?;
        let mut out=BufWriter::with_capacity(COPY_BUFFER,file);
        let mut local=BufReader::with_capacity(COPY_BUFFER,self.local);
        let mut local_position=None;
        let mut current=0u64;
        let mut last=Instant::now();
        local_work("rebuilding",current,self.remote.total,*received);
        let mut buf=vec![0u8;COPY_CHUNK];
        for (r,prior) in self.records.iter().zip(&self.reuse) {
            cancelled(cancel)?;
            if let Some(offset)=prior {
                // Adjacent unchanged source records form one sequential read span.
                // Do not discard buffered data with a seek at every member boundary.
                if local_position!=Some(*offset) {
                    io(local.seek(SeekFrom::Start(*offset)))?;
                }
                // Still verify the complete actual local header against the matching
                // record, before copying any of its bytes into the staged output.
                let header=r.header_size() as usize;
                check(header<=buf.len(),"local header length")?;
                io(local.read_exact(&mut buf[..header]))?;
                r.header(&buf[..header])?;
                io(out.write_all(&buf[..header]))?;
                current+=header as u64;
                let mut remaining=r.len()-header as u64;
                while remaining>0 {
                    cancelled(cancel)?;
                    let n=remaining.min(buf.len() as u64) as usize;
                    io(local.read_exact(&mut buf[..n]))?;
                    io(out.write_all(&buf[..n]))?;
                    remaining-=n as u64; current+=n as u64;
                    if last.elapsed()>=Duration::from_millis(150) {
                        local_work("rebuilding",current,self.remote.total,*received);
                        last=Instant::now(); tokio::task::yield_now().await;
                    }
                }
                local_position=Some(offset.checked_add(r.len()).ok_or_else(||invalid("source extent overflow"))?);
            } else {
                let data=bodies.remove(&r.offset).ok_or_else(||invalid("missing downloaded record"))?;
                io(out.write_all(&data))?; current+=data.len() as u64;
            }
            if last.elapsed()>=Duration::from_millis(150) {
                local_work("rebuilding",current,self.remote.total,*received);
                last=Instant::now(); tokio::task::yield_now().await;
            }
        }
        check(bodies.is_empty(),"unused record body")?;
        io(out.write_all(&self.central))?;io(out.write_all(&self.end))?;
        current+=self.central.len() as u64+self.end.len() as u64;
        check(current==self.remote.total,"rebuilt archive size")?;
        local_work("rebuilding",current,self.remote.total,*received);
        log::info!("[archive_delta] rebuilt bytes={} elapsed_ms={}",current,copying_started.elapsed().as_millis());
        let saving_started=Instant::now();
        // Flushing an entire archive may be slow on some disks; this is disk work,
        // not downloaded bytes or a measurable percentage. Keep one durable sync.
        local_work("saving",0,0,*received);
        cancelled(cancel)?;
        tokio::task::yield_now().await;
        cancelled(cancel)?;
        io(out.flush())?;
        cancelled(cancel)?;
        io(out.get_ref().sync_all())?;
        drop(out); drop(local);
        log::info!("[archive_delta] durable save elapsed_ms={}",saving_started.elapsed().as_millis());
        cancelled(cancel)?;

        // Re-read the actual staged file, not just an in-memory candidate hash.
        let verifying_started=Instant::now();
        let mut f=regular_file(staged)?;
        check(io(f.metadata())?.len()==self.remote.total,"staged size changed")?;
        let mut sha=Sha256::new(); let mut checked=0u64; last=Instant::now();
        local_work("verifying",0,self.remote.total,*received);
        loop {
            cancelled(cancel)?;
            let n=io(f.read(&mut buf))?; if n==0 {break;}
            checked+=n as u64;
            sha.update(&buf[..n]);
            if last.elapsed()>=Duration::from_millis(150) {
                local_work("verifying",checked,self.remote.total,*received);
                last=Instant::now();tokio::task::yield_now().await;
            }
        }
        let verified=checked==self.remote.total && hex::encode(sha.finalize())==expected_sha256;
        log::info!("[archive_delta] staged verification bytes={} elapsed_ms={} exact_sha={}",
            checked,verifying_started.elapsed().as_millis(),verified);
        check(verified,"rebuilt archive SHA-256 mismatch")?;
        local_work("verifying",checked,self.remote.total,*received);
        cancelled(cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::{BufRead,BufReader}, net::{TcpListener,TcpStream}, sync::{Arc,Mutex,atomic::{AtomicBool,AtomicUsize,Ordering}}, thread};

    fn push16(v:&mut Vec<u8>,x:u16){v.extend(x.to_le_bytes())}
    fn push32(v:&mut Vec<u8>,x:u32){v.extend(x.to_le_bytes())}
    fn crc32(data:&[u8])->u32{
        let mut x=0xffffffffu32;
        for b in data {x^=u32::from(*b);for _ in 0..8{x=(x>>1)^((0u32.wrapping_sub(x&1))&0xedb88320);}}
        !x
    }
    // Minimal stored ZIP32 fixture, identical layout rules to the deflated K2
    // archives. Payload sizes, CRCs, offsets and whole-file SHA are independent.
    fn zip(files:&[(String,Vec<u8>)])->Vec<u8>{ zip_method(files,0) }
    fn zip_method(files:&[(String,Vec<u8>)],method:u16)->Vec<u8>{
        let mut out=Vec::new(); let mut cd=Vec::new();
        for (name,bytes) in files {
            let off=out.len() as u32;let len=bytes.len() as u32;let crc=crc32(bytes);
            let packed=if method==8 {
                let mut enc=flate2::write::DeflateEncoder::new(Vec::new(),flate2::Compression::default());
                enc.write_all(bytes).unwrap();enc.finish().unwrap()
            } else {bytes.clone()};
            let compressed=packed.len() as u32;
            out.extend(b"PK\x03\x04");push16(&mut out,20);
            for x in [0,method,0,0] {push16(&mut out,x)}
            push32(&mut out,crc);push32(&mut out,compressed);push32(&mut out,len);
            push16(&mut out,name.len() as u16);push16(&mut out,0);
            out.extend(name.as_bytes());out.extend(&packed);
            cd.extend(b"PK\x01\x02");for x in [20,20,0,method,0,0] {push16(&mut cd,x)}
            push32(&mut cd,crc);push32(&mut cd,compressed);push32(&mut cd,len);
            push16(&mut cd,name.len() as u16);for _ in 0..4{push16(&mut cd,0)}
            push32(&mut cd,0);push32(&mut cd,off);cd.extend(name.as_bytes());
        }
        let off=out.len() as u32;let size=cd.len() as u32;
        out.extend(cd);out.extend(b"PK\x05\x06");push16(&mut out,0);push16(&mut out,0);
        push16(&mut out,files.len() as u16);push16(&mut out,files.len() as u16);
        push32(&mut out,size);push32(&mut out,off);push16(&mut out,0);out
    }
    fn fixture()->(Vec<u8>,Vec<u8>){
        let a:Vec<_>=(0..100).map(|i|(format!("ui/member-{i}.xml"),vec![i as u8;8192])).collect();
        let mut b=a.clone(); b[5].1=vec![240;128]; b[31].1=vec![241;200];
        b.insert(6,("ui/new.xml".into(),vec![242;80]));
        (zip(&a),zip(&b))
    }
    fn parse(raw:&[u8])->Vec<Record>{
        let t=tail(&raw[raw.len()-EOCD..],raw.len() as u64).unwrap();
        directory(&raw[t.start as usize..(t.start+t.size) as usize],&t).unwrap()
    }
    struct Mock {
        url:String, stop:Arc<AtomicBool>, requests:Arc<Mutex<Vec<(u64,u64,bool)>>>,
        handle:Option<thread::JoinHandle<()>>,
    }
    // mode 0 exact; 1 ignored Range; 2 changed validator; 3 wrong total;
    // 4 unexpected encoding; 5 short body; 6 duplicate ETag;
    // 7 duplicate Content-Range; 8 wrong Content-Length.
    // In every mode the recorded request is read-only.
    fn reply(mut sock:TcpStream, raw:&[u8], mode:u8, records:&Mutex<Vec<(u64,u64,bool)>>){
        // Accepted Windows sockets inherit a nonblocking listener. Make the
        // test connection blocking before reading its real request.
        sock.set_nonblocking(false).unwrap();
        let _=sock.set_read_timeout(Some(std::time::Duration::from_secs(3)));
        let _=sock.set_write_timeout(Some(std::time::Duration::from_secs(3)));
        let Ok(input_sock)=sock.try_clone() else{return;};
        let mut input=BufReader::new(input_sock);
        let mut line=String::new();
        if !matches!(input.read_line(&mut line),Ok(n) if n>0){return;}
        assert!(line.starts_with("GET /fixture HTTP/"));
        let mut range=None;let mut validator=false;
        loop{
            line.clear();
            if !matches!(input.read_line(&mut line),Ok(n) if n>0){return;}
            if line=="\r\n"{break}
            let (k,v)=line.trim().split_once(':').unwrap();
            if k.eq_ignore_ascii_case("range"){
                let (a,b)=v.trim().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                range=Some((a.parse::<u64>().unwrap(),b.parse::<u64>().unwrap()));
            } else if k.eq_ignore_ascii_case("if-match"){validator=v.trim()=="\"fixture-v1\"";}
        }
        let (start,last)=range.expect("client must issue exact range");
        assert!(start<=last && last<raw.len() as u64);
        let mut list=records.lock().unwrap();let n=list.len();list.push((start,last,validator));drop(list);
        if mode==1{let _=sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\nConnection: close\r\n\r\n");return}
        let body=&raw[start as usize..=last as usize];
        let tag=if mode==2&&n>0{"\"fixture-v2\""}else{"\"fixture-v1\""};
        let total=raw.len()+if mode==3{1}else{0};
        let length=body.len()+if mode==8{1}else{0};
        let extra=match mode{
            4=>"Content-Encoding: gzip\r\n".to_string(),
            6=>format!("ETag: {tag}\r\n"),
            7=>format!("Content-Range: bytes {start}-{last}/{total}\r\n"),
            _=>String::new(),
        };
        let hdr=format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {length}\r\nContent-Range: bytes {start}-{last}/{total}\r\nETag: {tag}\r\n{extra}Connection: close\r\n\r\n");
        if sock.write_all(hdr.as_bytes()).is_err(){return;}
        let _=sock.write_all(if mode==5 {&body[..body.len()-1]} else {body});
    }
    impl Mock {
        fn start(raw:Vec<u8>,mode:u8)->Self {
            let listener=TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url=format!("http://{}/fixture",listener.local_addr().unwrap());
            let stop=Arc::new(AtomicBool::new(false));let requests=Arc::new(Mutex::new(Vec::new()));
            let (s,r)=(stop.clone(),requests.clone());
            let handle=thread::spawn(move||while !s.load(Ordering::SeqCst) {
                match listener.accept(){
                    Ok((sock,_))=>reply(sock,&raw,mode,&r),
                    Err(e) if e.kind()==std::io::ErrorKind::WouldBlock=>thread::sleep(Duration::from_millis(2)),
                    Err(e)=>panic!("{e}"),
                }
            });
            Mock{url,stop,requests,handle:Some(handle)}
        }
    }
    impl Drop for Mock{
        fn drop(&mut self){
            self.stop.store(true,Ordering::SeqCst);
            if let Some(handle)=self.handle.take(){
                if handle.join().is_err() && !thread::panicking(){panic!("Range fixture worker failed");}
            }
        }
    }
    // The first missing request deliberately waits for actual client progress
    // from another request. A serial implementation cannot pass this fixture.
    struct ConcurrentMock {
        url:String, stop:Arc<AtomicBool>, observed:Arc<AtomicBool>,
        high:Arc<AtomicUsize>, handle:Option<thread::JoinHandle<()>>,
    }
    impl ConcurrentMock {
        fn start(raw:Vec<u8>, missing:Vec<u64>, fault:bool)->Self {
            let listener=TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url=format!("http://{}/fixture",listener.local_addr().unwrap());
            let stop=Arc::new(AtomicBool::new(false));
            let observed=Arc::new(AtomicBool::new(false));
            let high=Arc::new(AtomicUsize::new(0));
            let active=Arc::new(AtomicUsize::new(0));
            let raw=Arc::new(raw);
            let missing=Arc::new(missing);
            let (st,ob,hi)=(stop.clone(),observed.clone(),high.clone());
            let handle=thread::spawn(move||{
                let mut workers=Vec::new();
                while !st.load(Ordering::SeqCst) {
                    match listener.accept(){
                        Ok((mut sock,_))=>{
                            let (raw,missing,ob,hi,active)=(raw.clone(),missing.clone(),ob.clone(),hi.clone(),active.clone());
                            workers.push(thread::spawn(move||{
                                sock.set_nonblocking(false).unwrap();
                                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                                sock.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                                let mut input=BufReader::new(sock.try_clone().unwrap());
                                let mut line=String::new();
                                if !matches!(input.read_line(&mut line),Ok(n) if n>0){return;}
                                assert!(line.starts_with("GET /fixture HTTP/"));
                                let mut range=None;let mut validator=false;
                                loop{
                                    line.clear();
                                    if !matches!(input.read_line(&mut line),Ok(n) if n>0){return;}
                                    if line=="\r\n"{break;}
                                    let (k,v)=line.trim().split_once(':').unwrap();
                                    if k.eq_ignore_ascii_case("range"){
                                        let(a,b)=v.trim().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                                        range=Some((a.parse::<u64>().unwrap(),b.parse::<u64>().unwrap()));
                                    }else if k.eq_ignore_ascii_case("if-match"){validator=v.trim()=="\"fixture-v1\"";}
                                }
                                let (start,end)=range.unwrap();
                                assert!(start<=end && end<raw.len() as u64);
                                let member=missing.contains(&start);
                                struct Active<'a>(Option<&'a AtomicUsize>);
                                impl Drop for Active<'_>{
                                    fn drop(&mut self){if let Some(n)=self.0{n.fetch_sub(1,Ordering::SeqCst);}}
                                }
                                let _active=if member{
                                    assert!(validator);
                                    hi.fetch_max(active.fetch_add(1,Ordering::SeqCst)+1,Ordering::SeqCst);
                                    Active(Some(active.as_ref()))
                                }else{Active(None)};
                                if member && start!=missing[0] {
                                    let waiting=Instant::now();
                                    while hi.load(Ordering::SeqCst)<2 && waiting.elapsed()<Duration::from_secs(3){
                                        thread::sleep(Duration::from_millis(2));
                                    }
                                    assert!(hi.load(Ordering::SeqCst)>=2,"expected overlapping range requests");
                                }
                                if member && start==missing[0] {
                                    let waiting=Instant::now();
                                    while !ob.load(Ordering::SeqCst) && waiting.elapsed()<Duration::from_secs(3){
                                        thread::sleep(Duration::from_millis(2));
                                    }
                                    assert!(ob.load(Ordering::SeqCst),"no other range made progress");
                                    if fault {
                                        let _=sock.write_all(b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                        return;
                                    }
                                }
                                let body=&raw[start as usize..=end as usize];
                                let hdr=format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: \"fixture-v1\"\r\nConnection: close\r\n\r\n",raw.len(),body.len());
                                if sock.write_all(hdr.as_bytes()).is_ok(){let _=sock.write_all(body);}
                            }));
                        }
                        Err(e) if e.kind()==std::io::ErrorKind::WouldBlock=>thread::sleep(Duration::from_millis(2)),
                        Err(e)=>panic!("{e}"),
                    }
                }
                for w in workers { if w.join().is_err()&&!thread::panicking(){panic!("Concurrent fixture worker failed");} }
            });
            Self{url,stop,observed,high,handle:Some(handle)}
        }
    }
    impl Drop for ConcurrentMock {
        fn drop(&mut self){
            self.stop.store(true,Ordering::SeqCst);
            if let Some(h)=self.handle.take(){if h.join().is_err()&&!thread::panicking(){panic!("Concurrent fixture failed");}}
        }
    }

    fn runtime()->tokio::runtime::Runtime{
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }
    fn client()->Client{Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap()}

    #[test]
    #[ignore = "requires local exact public ZIP central-directory metadata (no archive payload)"]
    fn actual_release_metadata_savings() {
        let root=std::path::PathBuf::from(std::env::var_os("S2_QA_ARCHIVE_METADATA_DIR").unwrap());
        for (platform,old_total,new_total) in [
            ("windows",1_346_701_964u64,1_346_726_496u64),
            ("linux",1_346_678_121u64,1_346_702_624u64),
        ] {
            let old_end=fs::read(root.join(format!("{platform}-0.eocd"))).unwrap();
            let new_end=fs::read(root.join(format!("{platform}-1.eocd"))).unwrap();
            let old_cd=fs::read(root.join(format!("{platform}-0.cd"))).unwrap();
            let new_cd=fs::read(root.join(format!("{platform}-1.cd"))).unwrap();
            let x=directory(&old_cd,&tail(&old_end,old_total).unwrap()).unwrap();
            let y=directory(&new_cd,&tail(&new_end,new_total).unwrap()).unwrap();
            let map:HashMap<_,_>=x.iter().map(|r|(r.name.as_slice(),r)).collect();
            let missing:Vec<_>=y.iter().filter(|r|!map.get(r.name.as_slice()).is_some_and(|p|r.matches(p))).collect();
            let changed_records=missing.iter().map(|r|r.len()).sum::<u64>();
            let compressed=missing.iter().map(|r|u64::from(r.compressed)).sum::<u64>();
            assert_eq!((x.len(),y.len(),missing.len()),(12531,12534,30));
            assert!(missing.iter().all(|r|r.len()<=MAX_RECORD));
            assert!(changed_records<=MAX_MISSING && missing.len()<=MAX_REQUESTS);
            let network_estimate=changed_records+new_cd.len() as u64+new_end.len() as u64;
            println!("actual {platform} target={new_total} reused={} missing={} compressed={compressed} missing_record_bytes={changed_records} metadata={} estimated_total_range_payload={network_estimate}",y.len()-missing.len(),missing.len(),new_cd.len()+new_end.len());
        }
    }

    #[test]
    fn fallback_progress_preserves_real_transfer() {
        // Prior metadata + normal-file bytes = 70, planned missing bytes=30.
        assert_eq!(fallback_total(100,30,70,70,1000).unwrap(),1070);
        assert_eq!(fallback_total(100,30,70,80,1000).unwrap(),1080);
        assert_eq!(fallback_total(100,30,70,100,1000).unwrap(),1100);
        assert!(fallback_total(100,30,70,69,1000).is_err());
        assert!(fallback_total(100,101,70,80,1000).is_err());
        assert!(fallback_total(u64::MAX,0,0,1,1).is_err());
    }

    #[test]
    fn exact_official_pinned_url_only() {
        let good="https://masterserver1.talesofnewerth.com/wb6/i686/releases/latest/52457821917-1/manifest.json";
        assert!(target_url(good,ARCHIVE).unwrap().ends_with("/files/game/resources0.s2z"));
        assert!(target_url(good,"game/maps/test.s2z").is_none());
        for bad in [
            "https://masterserver1.talesofnewerth.com/wb6/i686/latest/manifest.json",
            "https://masterserver1.talesofnewerth.com/wb6/i686/releases/beta/52457821917-1/manifest.json",
            "https://masterserver1.talesofnewerth.com/wb6/i686/releases/latest/01-1/manifest.json",
            "https://masterserver1.talesofnewerth.com/wb6/i686/releases/latest/1-1/manifest.json?q=1",
            "https://example.com/wb6/i686/releases/latest/1-1/manifest.json",
            "http://masterserver1.talesofnewerth.com/wb6/i686/releases/latest/1-1/manifest.json",
        ] {assert!(target_url(bad,ARCHIVE).is_none(),"{bad}")}
    }

    #[test]
    fn malformed_or_unsupported_zip_closes() {
        let (_,new)=fixture();
        let t=tail(&new[new.len()-EOCD..],new.len() as u64).unwrap();
        let cd=&new[t.start as usize..(t.start+t.size) as usize];
        assert_eq!(directory(cd,&t).unwrap().len(),101);
        let mut broken=cd.to_vec();
        // First member offset points into second: strict overlap/gap check.
        broken[42..46].copy_from_slice(&10u32.to_le_bytes());
        assert!(directory(&broken,&t).is_err());
        let mut broken=cd.to_vec();broken[8]=8; // descriptor flag
        assert!(directory(&broken,&t).is_err());
        assert!(tail(&new[new.len()-EOCD..new.len()-1],new.len() as u64).is_err());
        let dup=zip(&[("x".into(),vec![1]),("x".into(),vec![2])]);
        let t=tail(&dup[dup.len()-EOCD..],dup.len() as u64).unwrap();
        assert!(directory(&dup[t.start as usize..(t.start+t.size) as usize],&t).is_err());
    }

    #[test]
    fn exact_reconstruction_only_changed_payload_and_metadata() {
        runtime().block_on(async {
            let (old,new)=fixture();let server=Mock::start(new.clone(),0);
            let dir=tempfile::tempdir().unwrap();let source=dir.path().join("old.s2z");
            let staged=dir.path().join("staged.s2z");
            fs::write(&source,&old).unwrap();fs::write(&staged,b"preimage").unwrap();
            let sha=hex::encode(Sha256::digest(&new));let cancel=CancelToken::new();let mut got=0u64;
            let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
            let meta=got;let delta=plan.network_bytes();
            let remote=parse(&new);let before=parse(&old);
            let only=remote.iter().filter(|x|!before.iter().any(|p|p.matches(x))).map(Record::len).sum::<u64>();
            assert_eq!(delta,only);assert_eq!(plan.reuse.iter().filter(|x|x.is_none()).count(),3);
            let mut observed=Vec::new();let mut disk=Vec::new();
            plan.apply(&staged,&sha,&cancel,&mut got,|n|observed.push(n),|phase,n,total,received|disk.push((phase,n,total,received))).await.unwrap();
            assert_eq!(got,meta+delta);assert!(got*20<new.len() as u64);
            assert_eq!(fs::read(&source).unwrap(),old);assert_eq!(fs::read(&staged).unwrap(),new);
            assert!(observed.windows(2).all(|v|v[0]<=v[1]));
            assert!(disk.iter().all(|x|x.3==got)); // disk-only phase never advances transfer
            let r=server.requests.lock().unwrap();assert_eq!(r.len(),5);assert!(!r[0].2);assert!(r[1..].iter().all(|x|x.2));
            println!("fixture total={} reused={} metadata={} changed_records={} transferred={} exact_sha={}",new.len(),remote.len()-3,meta,delta,got,sha);
        });
    }

    #[test]
    fn deflated_records_rebuild_byte_exact_without_recompressing() {
        runtime().block_on(async {
            let a:Vec<_>=(0..64u32).map(|i|{
                let mut x=i+1;let mut data=Vec::new();
                for _ in 0..4096 {x^=x<<13;x^=x>>17;x^=x<<5;data.push(x as u8);}
                (format!("game/resource-{i}.bin"),data)
            }).collect();
            let mut b=a.clone();b[3].1=vec![31;256];b.insert(4,("game/new.bin".into(),vec![17;512]));
            let (old,new)=(zip_method(&a,8),zip_method(&b,8));
            let server=Mock::start(new.clone(),0);let dir=tempfile::tempdir().unwrap();
            let source=dir.path().join("old.s2z");let staged=dir.path().join("staged.s2z");
            fs::write(&source,&old).unwrap();fs::write(&staged,b"").unwrap();
            let cancel=CancelToken::new();let mut got=0;
            let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
            let reused=plan.reuse.iter().filter(|x|x.is_some()).count();
            let sha=hex::encode(Sha256::digest(&new));
            plan.apply(&staged,&sha,&cancel,&mut got,|_|{},|_,_,_,_|{}).await.unwrap();
            assert_eq!(reused,63);assert!(got*20<new.len() as u64);
            assert_eq!(fs::read(&source).unwrap(),old);assert_eq!(fs::read(&staged).unwrap(),new);
            println!("deflated fixture target={} transferred={} reused={reused} exact_sha={sha}",new.len(),got);
        });
    }

    #[test]
    fn ignored_ranges_or_changed_validator_never_stage() {
        runtime().block_on(async {
            let (old,new)=fixture();let d=tempfile::tempdir().unwrap();let p=d.path().join("old.s2z");fs::write(&p,&old).unwrap();
            for mode in [1,2,3,4,5,6,7,8] {
                let server=Mock::start(new.clone(),mode);let mut got=0;let cancel=CancelToken::new();
                assert!(Plan::prepare_with_client(client(),server.url.clone(),&p,new.len() as u64,&cancel,&mut got).await.is_err(),"mode {mode}");
                if mode==2 {assert_eq!(got,EOCD as u64,"mode {mode}");}
                else if mode==5 {assert!(got<EOCD as u64,"mode {mode}");}
                else {assert_eq!(got,0,"mode {mode}");}
                assert_eq!(server.requests.lock().unwrap().len(),if mode==2{2}else{1},"mode {mode}");
                assert_eq!(fs::read(&p).unwrap(),old,"mode {mode}"); // no mutation
            }
        });
    }
    #[test]
    fn corrupt_reuse_fails_sha_and_cancel_preserves_source_and_stage() {
        runtime().block_on(async {
            let (mut old,new)=fixture();let server=Mock::start(new.clone(),0);
            let first=parse(&old)[0].clone();old[(first.offset+first.header_size()) as usize]^=1;
            let dir=tempfile::tempdir().unwrap();let source=dir.path().join("old.s2z");let staged=dir.path().join("staged.s2z");
            fs::write(&source,&old).unwrap();fs::write(&staged,b"preimage").unwrap();
            let sha=hex::encode(Sha256::digest(&new));let cancel=CancelToken::new();let mut got=0;
            let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
            assert!(plan.apply(&staged,&sha,&cancel,&mut got,|_|{},|_,_,_,_|{}).await.unwrap_err().contains("SHA-256 mismatch"));
            assert_eq!(fs::read(&source).unwrap(),old);assert_ne!(fs::read(&staged).unwrap(),new);
            fs::write(&staged,b"preimage").unwrap();
            let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
            cancel.cancel();
            assert_eq!(plan.apply(&staged,&sha,&cancel,&mut got,|_|{},|_,_,_,_|{}).await.unwrap_err(),"CANCELLED");
            assert_eq!(fs::read(&source).unwrap(),old);assert_eq!(fs::read(&staged).unwrap(),b"preimage");
        });
    }

    #[test]
    fn same_layout_corruption_goes_directly_to_full_repair() {
        runtime().block_on(async{
            let (_,new)=fixture();let records=parse(&new);
            let mut damaged=new.clone();
            let first=records.iter().find(|r|r.compressed>0).unwrap();
            damaged[(first.offset+first.header_size()) as usize]^=1;
            let dir=tempfile::tempdir().unwrap();let source=dir.path().join("old.s2z");
            fs::write(&source,&damaged).unwrap();
            let server=Mock::start(new.clone(),0);let cancel=CancelToken::new();let mut got=0;
            let error=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.err().unwrap();
            assert!(error.contains("identical archive layout but local file needs repair"),"{error}");
            let tail=tail(&new[new.len()-EOCD..],new.len() as u64).unwrap();
            assert_eq!(got,tail.size+EOCD as u64);
            assert_eq!(server.requests.lock().unwrap().len(),2); // no member GETs
            assert_eq!(fs::read(&source).unwrap(),damaged);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(),1);
        });
    }

    #[test]
    fn parallel_ranges_complete_out_of_order_and_keep_actual_error_and_cancel_bytes() {
        for (fault,cancel_first) in [(false,false),(true,false),(false,true)] {
            runtime().block_on(async{
                let (old,new)=fixture();
                let old_records=parse(&old);
                let missing:Vec<_>=parse(&new).into_iter().filter(|r|!old_records.iter().any(|p|r.matches(p))).map(|r|r.offset).collect();
                assert_eq!(missing.len(),3);
                let server=ConcurrentMock::start(new.clone(),missing,fault);
                let dir=tempfile::tempdir().unwrap();let source=dir.path().join("old.s2z");
                let staged=dir.path().join("stage.s2z");
                fs::write(&source,&old).unwrap();fs::write(&staged,b"preimage").unwrap();
                let sha=hex::encode(Sha256::digest(&new));let cancel=CancelToken::new();
                let mut got=0;
                let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
                let before=got;let planned=plan.network_bytes();
                let gate=server.observed.clone();let cancel_on_progress=cancel.clone();
                let mut reports=Vec::new();
                let result=plan.apply(&staged,&sha,&cancel,&mut got,|current|{
                    reports.push(current);
                    gate.store(true,Ordering::SeqCst);
                    if cancel_first {cancel_on_progress.cancel();}
                },|_,_,_,_|{}).await;
                assert!(server.high.load(Ordering::SeqCst)>=2);
                assert!(server.high.load(Ordering::SeqCst)<=RANGES_AT_ONCE);
                assert!(reports.windows(2).all(|w|w[0]<=w[1]));
                assert_eq!(reports.last(),Some(&got));
                assert!(got>before && got<=before+planned);
                if fault || cancel_first {
                    let error=result.unwrap_err();
                    if cancel_first {assert_eq!(error,"CANCELLED");}
                    else {assert!(error.contains("invalid HTTP range"),"{error}");}
                    assert_eq!(fs::read(&staged).unwrap(),b"preimage");
                    // Only actual observed wire bytes inflate the full fallback denominator.
                    assert_eq!(fallback_total(before+planned,planned,before,got,new.len() as u64).unwrap(),got+new.len() as u64);
                }else{
                    result.unwrap();assert_eq!(got,before+planned);
                    assert_eq!(fs::read(&staged).unwrap(),new);
                }
                assert_eq!(fs::read(&source).unwrap(),old);
            });
        }
    }

    #[test]
    fn buffered_copy_reordered_spans_validate_every_local_header_and_saving_cancel() {
        use crate::app_profile::s2::S2AppProfile;
        runtime().block_on(async {
            // Reorder old source extents, interleave a missing record, and cross a
            // real copy-buffer boundary at unaligned local offsets.
            let a=("a.bin".into(),vec![17;COPY_BUFFER+31]);
            let b=("b.bin".into(),vec![33;111]);
            let c=("c.bin".into(),vec![42;777]);
            let d=("d.bin".into(),vec![61;934]);
            let old=zip(&[a.clone(),b,c.clone(),d.clone()]);
            let new=zip(&[c,a,("b.bin".into(),vec![44;113]),d]);
            let hash=hex::encode(Sha256::digest(&new));
            let dir=tempfile::tempdir().unwrap();
            let source=dir.path().join("old.s2z");
            fs::write(&source,&old).unwrap();
            let cancel=CancelToken::new();
            let server=Mock::start(new.clone(),0);
            let mut got=0;
            let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
            assert!(plan.reuse[0].unwrap()>plan.reuse[1].unwrap());
            assert!(plan.reuse[2].is_none());
            let stage=S2AppProfile::stage_patch(&source).unwrap();
            let mut phases=Vec::new();
            plan.apply(&stage,&hash,&cancel,&mut got,|_|{},|step,n,total,received|
                phases.push((step,n,total,received))).await.unwrap();
            assert_eq!(fs::read(&stage).unwrap(),new);
            assert_eq!(fs::read(&source).unwrap(),old);
            assert!(phases.iter().any(|x|*x==("saving",0,0,got)));
            assert!(phases.iter().all(|x|x.3==got));
            assert_eq!(phases.last(),Some(&("verifying",new.len() as u64,new.len() as u64,got)));
            drop(stage);

            // Corrupt a reused local header without touching its central directory.
            // Directory matching may nominate it but actual copy must reject it.
            let mut bad=old.clone();bad[4]^=1;
            fs::write(&source,&bad).unwrap();
            let mut got=0;
            let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
            let stage=S2AppProfile::stage_patch(&source).unwrap();
            let error=plan.apply(&stage,&hash,&cancel,&mut got,|_|{},|_,_,_,_|{}).await.unwrap_err();
            assert!(error.contains("local header mismatch"),"{error}");
            assert_eq!(fs::read(&source).unwrap(),bad);
            drop(stage);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(),1);

            // Cancellation once all bytes are rebuilt, before durable saving or
            // readback, must leave only the original archive; no confirmed stage.
            fs::write(&source,&old).unwrap();
            let mut got=0;
            let plan=Plan::prepare_with_client(client(),server.url.clone(),&source,new.len() as u64,&cancel,&mut got).await.unwrap();
            let stage=S2AppProfile::stage_patch(&source).unwrap();
            let error=plan.apply(&stage,&hash,&cancel,&mut got,|_|{},|step,_,_,_| {
                if step=="saving" {cancel.cancel();}
            }).await.unwrap_err();
            assert_eq!(error,"CANCELLED");
            drop(stage);
            assert_eq!(fs::read(&source).unwrap(),old);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(),1);
        });
    }

    fn full_mock(mut files:HashMap<String,Vec<u8>>,cancel:Option<CancelToken>)->(String,thread::JoinHandle<()>){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base=format!("http://{}/files/",listener.local_addr().unwrap());
        let worker=thread::spawn(move||{
            while !files.is_empty(){
                let start=std::time::Instant::now();
                let mut conn=loop{
                    match listener.accept(){
                        Ok((s,_))=>break s,
                        Err(e) if e.kind()==std::io::ErrorKind::WouldBlock && start.elapsed()<Duration::from_secs(4)
                            =>thread::sleep(Duration::from_millis(2)),
                        Err(e)=>panic!("Full-file mock did not receive its expected request: {e}"),
                    }
                };
                conn.set_nonblocking(false).unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                conn.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader=BufReader::new(conn.try_clone().unwrap());
                let mut line=String::new();reader.read_line(&mut line).unwrap();
                let name=line.split_whitespace().nth(1).unwrap().strip_prefix("/files/").unwrap();
                let body=files.remove(name).expect("unique expected whole-file request");
                while {line.clear();reader.read_line(&mut line).unwrap()>0 && line!="\r\n"}{}
                write!(conn,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
                if let Some(cancel)=&cancel{
                    let _=conn.write_all(&body[..body.len().min(1024)]);
                    cancel.cancel();
                    return;
                }
                conn.write_all(&body).unwrap();
            }
        });
        (base,worker)
    }

    #[test]
    fn parallel_file_progress_feeds_real_archive_reuse_and_full_fallback(){
        use crate::app_profile::{patch::{Patch,Progress},s2::S2AppProfile,Manifest,ManifestFile};
        for (corrupt,cancel_full) in [(false,false),(true,false),(true,true)]{
            runtime().block_on(async{
                let (mut old,new)=fixture();
                if corrupt {
                    let first=parse(&old)[0].clone();
                    old[(first.offset+first.header_size()) as usize]^=1;
                }
                let dir=tempfile::tempdir().unwrap();
                let root=dir.path();
                fs::create_dir(root.join("game")).unwrap();
                let source=root.join("game/resources0.s2z");
                fs::write(&source,&old).unwrap();
                let server=Mock::start(new.clone(),0);
                let c=client();let cancel=CancelToken::new();let mut received=0;
                let plan=Plan::prepare_with_client(c.clone(),server.url.clone(),&source,new.len() as u64,&cancel,&mut received).await.unwrap();
                let planned=plan.network_bytes();
                let small=b"small ordinary file".to_vec();
                let small2=b"another ordinary file".to_vec();
                let sha=format!("{:x}",Sha256::digest(&new));
                let manifest=Manifest{version:"test".into(),files:[
                    ("small.bin".into(),ManifestFile{size:small.len() as u64,sha256:format!("{:x}",Sha256::digest(&small))}),
                    ("small2.bin".into(),ManifestFile{size:small2.len() as u64,sha256:format!("{:x}",Sha256::digest(&small2))}),
                    ("game/resources0.s2z".into(),ManifestFile{size:new.len() as u64,sha256:sha.clone()})
                ].into_iter().collect()};
                let (base,ordinary)=full_mock([("small.bin".into(),small.clone()),("small2.bin".into(),small2.clone())].into_iter().collect(),None);
                let progress_log=Mutex::new(Vec::new());
                let report=|got,total|progress_log.lock().unwrap().push((got,total));
                let ordinary_size=(small.len()+small2.len()) as u64;
                let total=received+planned+ordinary_size;
                let progress=Progress::new(&report,received,total);
                let patch=Patch{client:&c,game_folder:root,base_url:&base,manifest:&manifest,pinned:true,cancel:&cancel};
                let mut result=patch.download(vec![("small.bin".into(),small.len() as u64),("small2.bin".into(),small2.len() as u64)],&progress).await.unwrap();
                result.repaired.sort();
                assert_eq!(result.repaired,["small.bin","small2.bin"]);
                ordinary.join().unwrap();
                let (mut got,total)=progress.finish();
                assert_eq!(got,received+ordinary_size);
                let before=got;
                let temp=S2AppProfile::stage_patch(&source).unwrap();
                let delta=plan.apply(&temp,&sha,&cancel,&mut got,|n|report(n,total),|_,_,_,_|{}).await;
                let temp=if corrupt{
                    assert!(delta.unwrap_err().contains("SHA-256 mismatch"));
                    assert!(planned>0);
                    assert_eq!(got-before,planned);
                    assert_eq!(fs::read(&source).unwrap(),old);
                    let new_total=fallback_total(total,planned,before,got,new.len() as u64).unwrap();
                    let (base,worker)=full_mock([("game/resources0.s2z".into(),new.clone())].into_iter().collect(),cancel_full.then(||cancel.clone()));
                    let full=Patch{base_url:&base,..patch};
                    let fallback=Progress::new(&report,got,new_total);
                    let result=full.full_to_stage("game/resources0.s2z",new.len() as u64,&temp,&fallback).await;
                    worker.join().unwrap();
                    if cancel_full{
                        assert_eq!(result.unwrap_err(),"CANCELLED");
                        drop(temp);
                        assert_eq!(fs::read(&source).unwrap(),old);
                        assert_eq!(fs::read_dir(root.join("game")).unwrap().count(),1);
                        assert_eq!(fs::read(root.join("small.bin")).unwrap(),small);
                        assert_eq!(fs::read(root.join("small2.bin")).unwrap(),small2);
                        // A new attempt has its own counters and reuses the already
                        // verified small files. Only the archive remains outstanding.
                        cancel.reset();
                        let retry_server=Mock::start(new.clone(),0);
                        let mut retry_got=0;
                        let retry_plan=Plan::prepare_with_client(c.clone(),retry_server.url.clone(),&source,new.len() as u64,&cancel,&mut retry_got).await.unwrap();
                        let retry_planned=retry_plan.network_bytes();
                        let retry_before=retry_got;
                        let retry_total=retry_got+retry_planned;
                        let retry_temp=S2AppProfile::stage_patch(&source).unwrap();
                        let retry_reports=Mutex::new(Vec::new());
                        let retry_report=|n,t|retry_reports.lock().unwrap().push((n,t));
                        assert!(retry_plan.apply(&retry_temp,&sha,&cancel,&mut retry_got,|n|retry_report(n,retry_total),|_,_,_,_|{}).await.unwrap_err().contains("SHA-256 mismatch"));
                        assert_eq!(retry_got-retry_before,retry_planned);
                        let retry_total=fallback_total(retry_total,retry_planned,retry_before,retry_got,new.len() as u64).unwrap();
                        let (base,worker)=full_mock([("game/resources0.s2z".into(),new.clone())].into_iter().collect(),None);
                        let full=Patch{client:&c,game_folder:root,base_url:&base,manifest:&manifest,pinned:true,cancel:&cancel};
                        let fallback=Progress::new(&retry_report,retry_got,retry_total);
                        assert!(full.full_to_stage("game/resources0.s2z",new.len() as u64,&retry_temp,&fallback).await.unwrap());
                        worker.join().unwrap();
                        assert_eq!(fallback.finish(),(retry_total,retry_total));
                        assert!(retry_reports.lock().unwrap().windows(2).all(|w|w[0].0<=w[1].0));
                        retry_temp
                    }else{
                        assert!(result.unwrap());
                        assert_eq!(fallback.finish(),(new_total,new_total));
                        temp
                    }
                }else{
                    assert!(delta.is_ok());
                    assert_eq!(got,total);
                    temp
                };
                S2AppProfile::commit_patch(temp,&source).unwrap();
                assert_eq!(fs::read(&source).unwrap(),new);
                assert_eq!(fs::read(root.join("small.bin")).unwrap(),small);
                assert_eq!(fs::read(root.join("small2.bin")).unwrap(),small2);
                assert!(progress_log.lock().unwrap().windows(2).all(|w|w[0].0<=w[1].0));
            });
        }
    }
}

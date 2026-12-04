use super::*;
use super::super::gateway_pipeline::tests::{Hub, fixture};

struct Sandbox(PathBuf, String);
impl Sandbox {
    fn cfg(&self) -> DispatchConfig {
        serde_json::from_value(json!({"url":"http://127.0.0.1:1","label":self.1,"workdir":self.0.join("disk")})).unwrap()
    }
    fn new() -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("bridge-owner-test-{}-{}-{}", std::process::id(), now_ms(), seq));
        fs::create_dir_all(&root).unwrap();
        // BR#6992 follow-up: a UNIQUE gateway label per sandbox gives every
        // test its OWN lifecycle root under $HOME/.bridge/lifecycle/. The
        // suite previously shared one root (fixed url + label), so every
        // measure's evidence du counted OTHER tests' concurrent writes —
        // byte-exact assertions across passes were an order-lottery (the
        // 2026-11-28 CI run lost it: an 8 KiB seed written by a sibling
        // test landed inside a climb window and shifted the grant). The
        // label keys the root (stable_key(url, label)) and Drop removes it.
        Self(root, format!("workspace-tests-{seq}"))
    }
    fn owner(&self) -> Owner {
        // 127.0.0.1:1 refuses instantly — the liveness query must fail FAST
        // in tests that exercise the hub-unreachable path (and never stall
        // on DNS for .invalid-style hostnames).
        let cfg = self.cfg();
        let ledger = self.0.join("journal"); let allocations = self.0.join("disk/workspaces");
        fs::create_dir_all(&ledger).unwrap(); fs::create_dir_all(&allocations).unwrap();
        Owner { cfg, ledger, allocations: allocations.canonicalize().unwrap(),
            pending_faults: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())), pending_progress: std::sync::Arc::new(std::sync::Mutex::new(None)), evidence_swept_at: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)) }
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        if let Ok(lifecycle) = super::super::gateway_pipeline::root(&self.cfg()) { let _ = fs::remove_dir_all(lifecycle); }
    }
}
fn ticket(id: &str) -> Ticket { Ticket { task_id: id.into(), session: format!("session-{id}") } }
fn attempt(ticket: &Ticket) -> Ownership { Ownership::Attempt { ticket: ticket.clone(), host:"host".into(), generation:1, attempt_id:format!("attempt-{}",ticket.session) } }
fn released(owner: &Ownership) -> lifecycle::Released {
    let reply = match owner {
        Ownership::Reservation { ticket } => json!({"kind":"released","task_id":ticket.task_id}),
        Ownership::Attempt { ticket, host, generation, attempt_id } => json!({"attempt":{"host":host,"session":ticket.session,"generation":generation,"attempt_id":attempt_id,"phase":"quiesced"}}),
    };
    lifecycle::Released::from_hub(owner,&reply).unwrap()
}
fn ready(owner: &Owner) { owner.measure().unwrap(); }
fn assert_source_not_removed(owner:&Owner,id:&str,root:&Path) {
    assert!(root.exists());assert!(!matches!(owner.read(id).unwrap().phase,Phase::Removed { .. }));
    if let Ok(entries)=fs::read_dir(owner.ledger.join("removals")) {
        for entry in entries {
            let receipt:Removal=serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap();
            assert_ne!(receipt.resource_id,id,"retained source was counted as reclaimed");
        }
    }
}
fn configure(path: &Path, root: &Path) {
    for (key,value) in [("user.name","Workspace test".into()),("user.email","workspace@example.test".into()),("gpg.format","ssh".into()),("user.signingkey",root.join("signing").to_string_lossy().into_owned()),("gpg.ssh.program","/usr/bin/ssh-keygen".into())] {
        git(path,&["config","--local",key,&value]).unwrap();
    }
}

#[test]
fn inspection_uses_only_the_active_attempt_from_the_owner_ledger() {
    let sandbox = Sandbox::new();
    let owner = sandbox.owner();
    let wanted = ticket("BR#42");
    let other = ticket("BR#43");
    for (id, phase) in [
        ("active", Phase::InUse { owner: attempt(&wanted) }),
        ("released", Phase::Released { owner: attempt(&wanted) }),
        ("preparing", Phase::InUse { owner: Ownership::Reservation { ticket: wanted.clone() } }),
        ("other", Phase::InUse { owner: attempt(&other) }),
    ] {
        owner.save(&Resource {
            version: 1, id: id.into(), location: Location::Managed { root: owner.allocations.join(id) },
            phase, observed_bytes: 0, checked_at: 0, retry_at: 0, error: None, last_activity_at: 0, retained_value: None, adopted_from: None, reset_at: None, reset_reason: None, task_lineage: None, class: None, quota_bytes: None, disposal_deadline: None,
        }).unwrap();
    }
    assert_eq!(owner.active_paths_for_task("BR#42").unwrap(), vec![owner.allocations.join("active/work")]);
    assert!(owner.active_paths_for_task("BR#44").unwrap().is_empty());
}

#[test]
fn nested_legacy_caches_are_discovered_without_adopting_unpublished_inputs() {
    let sandbox = Sandbox::new();
    let owner = sandbox.owner();
    let scratch = sandbox.0.canonicalize().unwrap().join("scratch");
    let repository = scratch.join("repo");
    let target = repository.join("target");
    let standalone = scratch.join("old-target");
    for path in [&target, &standalone] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    }
    git(&repository, &["init"]).unwrap();
    fs::write(repository.join(".gitignore"), "target/\n").unwrap();
    fs::write(repository.join("draft"), "unpublished work").unwrap();
    fs::write(standalone.join(".rustc_info.json"), "{}").unwrap();
    legacy::adopt_nested_caches(&owner, &scratch).unwrap();
    assert_eq!(owner.records().unwrap().len(), 2);

    fs::write(target.join("input"), "tracked input").unwrap();
    git(&repository, &["add", "-f", "target/input"]).unwrap();
    assert!(!legacy::is_nested_cache(&target).unwrap());
    let launches = gateway_pipeline::root(&owner.cfg).unwrap().join("launches");
    fs::create_dir_all(&launches).unwrap();
    let launch = launches.join("active.json");
    let cache_id = legacy::allocation_id("generated", &standalone).unwrap();
    let mut cache = owner.read(&cache_id).unwrap();
    fs::write(&launch, json!({"scratch": scratch.parent().unwrap()}).to_string()).unwrap();
    assert!(owner.advance(&mut cache).unwrap_err().contains("active execution journal"));
    fs::write(&launch, json!({"cfg": {"workdir": scratch.parent().unwrap()}}).to_string()).unwrap();
    let status = owner.reconcile(&[]).unwrap();
    if standalone.exists() {
        // Other Linux test processes can temporarily deny /proc visibility.
        let retained = owner.read(&cache_id).unwrap();
        assert!(retained.error.as_deref().is_some_and(|error| error.contains("incomplete")),
            "unexpected cache hold: {:?}", retained.error);
        assert_eq!(status.reclaimed_bytes, 0);
    } else {
        assert!(status.reclaimed_bytes > 0);
    }
    assert!(target.join("input").exists());
    assert_eq!(fs::read_to_string(repository.join("draft")).unwrap(), "unpublished work");
}

#[test]
fn allocation_is_write_ahead_unique_per_claim_and_cannot_be_rebound_to_another_fence() {
    let sandbox=Sandbox::new(); let owner=sandbox.owner(); ready(&owner);
    let t=ticket("one"); let allocation=owner.allocate(&t,None).unwrap();
    let mut record=owner.read(&allocation.id).unwrap();
    assert!(matches!(record.phase,Phase::InUse {owner:Ownership::Reservation {..}}));
    allocation.bind(&attempt(&t)).unwrap();
    let mut other=attempt(&t); if let Ownership::Attempt {generation,..}=&mut other {*generation=2;}
    assert!(allocation.bind(&other).is_err());
    assert!(owner.allocate(&t,None).is_err());
    let root=allocation.root.clone(); drop(allocation);
    assert!(owner.allocate(&t,None).is_err(),"a new process cannot resurrect an old allocation");
    let next=Ticket {session:"next".into(),..t};
    assert_ne!(owner.allocate(&next,None).unwrap().root,root);
    record=owner.read(&journal::stable_key(&["one","session-one"])).unwrap();
    assert!(matches!(record.phase,Phase::InUse {owner:Ownership::Attempt {generation:1,..}}));
}

#[test]
fn clean_published_source_and_build_bytes_are_reclaimed_while_twenty_jobs_stay_active() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("retired");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.root.join("cache/cargo/object"),vec![7u8;1024*1024]).unwrap();
    a.bind(&attempt(&t)).unwrap();let root=a.root.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    let mut protected=Vec::new();
    for n in 0..21 {
        let t=ticket(&format!("active-or-held-{n}"));let a=owner.allocate(&t,None).unwrap();
        fs::write(a.work.join("active-input"),"keep this writer's data").unwrap();protected.push(t);
    }
    let changing=owner.allocations.join(journal::stable_key(&[&protected[0].task_id,&protected[0].session])).join("tmp/rotating-build-file");
    let stop=Arc::new(AtomicBool::new(false));let stopped=stop.clone();
    let writer=std::thread::spawn(move || while !stopped.load(Ordering::SeqCst) {let _=fs::write(&changing,vec![3u8;4096]);let _=fs::remove_file(&changing);});
    let before=disk_bytes(&owner.allocations).unwrap();
    let status=owner.reconcile(&protected).unwrap();
    stop.store(true,Ordering::SeqCst);writer.join().unwrap();
    assert!(!root.exists(),"retired workspace was not physically removed: {}",owner.report().unwrap());
    assert!(status.reclaimed_bytes>=1024*1024);
    assert!(disk_bytes(&owner.allocations).unwrap()<before);
    for t in &protected {assert!(owner.allocations.join(journal::stable_key(&[&t.task_id,&t.session])).join("work/active-input").exists());}
    let restarted=sandbox.owner();assert_eq!(restarted.reconcile(&protected).unwrap().reclaimed_bytes,status.reclaimed_bytes,"restart double-counted deletion");
}

#[test]
fn unreachable_origin_and_dirty_source_never_count_as_reclaimed() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("publish-failure");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    git(&work,&["remote","set-url","origin",sandbox.0.join("unavailable.git").to_str().unwrap()]).unwrap();
    let status=owner.reconcile(&[]).unwrap();assert_source_not_removed(&owner,&id,&root);
    let mut record=owner.read(&id).unwrap();assert!(record.error.is_some());
    git(&work,&["remote","set-url","origin",source.to_str().unwrap()]).unwrap();
    fs::write(work.join("tracked"),"newer unpublished work").unwrap();
    record.retry_at=0;owner.save(&record).unwrap();
    assert_eq!(owner.reconcile(&[]).unwrap().reclaimed_bytes,status.reclaimed_bytes);assert_source_not_removed(&owner,&id,&root);assert!(fs::read_to_string(work.join("tracked")).unwrap().contains("newer"));
}

#[test]
fn interrupted_deletion_retries_only_the_tombstone_and_preserves_reused_original_path() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("crash");let a=owner.allocate(&t,None).unwrap();let id=a.id.clone();let root=a.root.clone();drop(a);
    let trash=root.parent().unwrap().join(format!(".bridge-reclaim-{id}"));
    fs::write(root.join("tmp/large"),vec![1u8;512*1024]).unwrap();let bytes=disk_bytes(&root).unwrap();fs::rename(&root,&trash).unwrap();
    let mut record=owner.read(&id).unwrap();record.phase=Phase::Deleting {operation_id:"fixture-crash-removal".into(),bytes_before:bytes,repositories:vec![],trash:trash.clone()};owner.save(&record).unwrap();
    fs::create_dir_all(&root).unwrap();fs::write(root.join("new-owner"),"never remove me").unwrap();
    let restarted=sandbox.owner();assert!(restarted.reconcile(&[]).unwrap().reclaimed_bytes>=512*1024);
    assert!(!trash.exists());assert_eq!(fs::read_to_string(root.join("new-owner")).unwrap(),"never remove me");
}

#[cfg(unix)]
#[test]
fn budget_counts_aliased_nested_allocations_once() {
    let sandbox = Sandbox::new();
    let owner = sandbox.owner();
    let repos = PathBuf::from(&owner.cfg.workdir).join("repos");
    let cache = repos.join("cached-clone");
    let allocation = cache.join("legacy-worktree");
    let nested = allocation.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(cache.join("cache-data"), vec![1u8; 64 * 1024]).unwrap();
    fs::write(nested.join("managed-data"), vec![2u8; 128 * 1024]).unwrap();
    let alias = sandbox.0.join("cache-alias");
    std::os::unix::fs::symlink(&cache, &alias).unwrap();

    for (id, root) in [
        ("physical", allocation.clone()),
        ("alias", alias.join("legacy-worktree")),
        ("nested", nested),
    ] {
        owner.save(&Resource {
            version: 1, id: id.into(), location: Location::Legacy { root, task: None },
            phase: Phase::LegacyUnproved, observed_bytes: 0, checked_at: 0, retry_at: 0, error: None, last_activity_at: 0, retained_value: None, adopted_from: None, reset_at: None, reset_reason: None, task_lineage: None, class: None, quota_bytes: None, disposal_deadline: None,
        }).unwrap();
    }
    let allocation_bytes = disk_bytes(&allocation).unwrap();
    let status = owner.measure().unwrap();
    assert_eq!(status.managed_bytes, allocation_bytes);
    assert_eq!(status.cache_bytes, disk_bytes(&repos).unwrap() - allocation_bytes);
    assert_eq!(owner.read("alias").unwrap().observed_bytes, allocation_bytes);
}

#[test]
fn scratch_inputs_outside_nested_repositories_are_retained_and_budget_blocks_growth() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    // The premise below (the budget leg blocks growth) needs admissible >= 1;
    // this record's bytes are all PRESERVED (retained scratch source), so
    // admissible is the evidence du of this sandbox's PRIVATE lifecycle root
    // — filled deterministically by ready()'s reserve refill (BR#6992
    // follow-up made that refill create its own root; before that, a cold
    // $HOME measured du-of-missing-dir 0 and this passed only when sibling
    // tests happened to warm the shared root first).
    let t=ticket("scratch");let a=owner.allocate(&t,None).unwrap();fs::write(a.work.join("unpublished-plan"),"keep").unwrap();
    let id=a.id.clone();let root=a.root.clone();drop(a);owner.release(&released(&Ownership::Reservation {ticket:t})).unwrap();
    owner.reconcile(&[]).unwrap();assert_source_not_removed(&owner,&id,&root);assert_eq!(fs::read_to_string(root.join("work/unpublished-plan")).unwrap(),"keep");assert!(owner.read(&id).unwrap().error.unwrap().contains("non-Git"));
    let held=owner.measure_with_limits(1,0).unwrap();assert!(matches!(held.admission,Admission::Held {..}));
    assert!(owner.allocate(&ticket("new-allocation"),None).is_err());
}

#[test]
fn a_real_open_descriptor_prevents_retirement_and_an_independent_pass_can_retry() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("reader");let a=owner.allocate(&t,None).unwrap();fs::write(a.root.join("tmp/open"),vec![0u8;8192]).unwrap();
    let file=fs::File::open(a.root.join("tmp/open")).unwrap();let root=a.root.clone();let id=a.id.clone();drop(a);owner.release(&released(&Ownership::Reservation {ticket:t})).unwrap();
    assert_eq!(owner.reconcile(&[]).unwrap().reclaimed_bytes,0);assert!(root.exists());drop(file);
    // BR#24197 — the re-claim must tolerate a transient ladder fault exactly
    // as production does: a failed advance re-arms a 30s retry and an
    // INDEPENDENT pass completes the removal. A loaded CI runner (4 test
    // threads, du spawns, churning /proc) hits microsecond fault windows —
    // the single-pass assert made the suite red while the engine was doing
    // its job. retry_at=0 between passes models the retry interval elapsing;
    // the removal is the assertion, never zero-fault. Transient faults are
    // independent, not streaky, so three tries cover a lone CI window while
    // capping this test's reader-walk cost (each pass pays one). A
    // PERSISTENT fault still fails: the loop exhausts, the last pass-end
    // line names the record and error, and both asserts fire.
    let mut reclaimed=0;
    for _ in 0..3 {
        let mut r=owner.read(&id).unwrap();r.retry_at=0;owner.save(&r).unwrap();
        reclaimed=owner.reconcile(&[]).unwrap().reclaimed_bytes;
        if reclaimed>0 { break; }
    }
    assert!(reclaimed>0,"the released record is reclaimed by an independent pass once no descriptor holds it");
    assert!(!root.exists());
}

#[test]
fn controller_reconciles_unrelated_disk_with_a_held_execution_during_update_drain() {
    let hub=Hub::new(|request| match request["params"]["arguments"]["command"]["kind"].as_str() {
        Some("writer_receipt")=>Some(json!({"kind":"writer_receipt_missing"})),
        _=>Some(json!({"kind":"no_eligible_work"})),
    });
    let (cfg,ready,snap)=fixture(&hub);let owner=Owner::open(&cfg).unwrap();owner.measure().unwrap();
    let held=super::super::attempt_journal::Record {owner:Ownership::Attempt {ticket:ticket("unknown-writer"),host:cfg.label.clone().unwrap(),generation:1,attempt_id:"unknown-attempt".into()},host:cfg.label.clone().unwrap(),url:cfg.url.clone(),observed_at:now_ms(),process:None,disposition:super::super::attempt_journal::Disposition::Pending,work:super::super::attempt_journal::Work::Unproven {outcome:super::super::attempt_journal::Outcome {kind:super::super::attempt_journal::OutcomeKind::Completed,exit_code:None,stdout_tail:"captured result retained without writer proof".into(),stderr_tail:String::new(),acp_prompt_observed_at: None, acp_parent_prompt_observed_at: None, acp_parent_teardown_observed_at: None, cause: None, resource: None, background_yield: None},worktree:None}};
    journal::insert(&gateway_pipeline::terminal_root(&cfg).unwrap(),held).unwrap();
    let mut controller=super::super::gateway_pipeline::Controller::new(&cfg,&ready,&snap);
    let deadline=Instant::now()+Duration::from_secs(60);
    while controller.held_for_test()==0 {controller.tick(&snap,false,true).unwrap();assert!(Instant::now()<deadline,"fixture never reached a real held execution");std::thread::sleep(Duration::from_millis(5));}
    let t=ticket("reclaim");let a=owner.allocate(&t,None).unwrap();let root=a.root.clone();drop(a);owner.release(&released(&Ownership::Reservation {ticket:t})).unwrap();
    controller.force_workspace_pass();
    while root.exists() { controller.tick(&snap,false,true).unwrap();assert!(Instant::now()<deadline,"update drain starved workspace retirement");std::thread::sleep(Duration::from_millis(5)); }
    assert_eq!(controller.held_for_test(),1,"maintenance must not resolve or discard unknown writers");
    drop(controller);drop(ready);let _=fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
}

#[test]
fn repository_cache_is_owned_but_cannot_be_evicted_until_its_last_worktree_is_preserved() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);let t=ticket("cache-user");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    let cache=repo_cache_path(&owner.cfg.workdir,source.to_str().unwrap());
    let cache_id=format!("cache-{}",journal::stable_key(&[&cache.to_string_lossy()]));
    let mut r=owner.read(&cache_id).unwrap();r.phase=Phase::Cached {last_used_at:0};owner.save(&r).unwrap();
    a.bind(&attempt(&t)).unwrap();drop(a);
    owner.reconcile(&[t.clone()]).unwrap();assert!(cache.exists(),"cache with a live dependent worktree was removed");
    owner.release(&released(&attempt(&t))).unwrap();owner.reconcile(&[]).unwrap();
    let mut r=owner.read(&cache_id).unwrap();r.retry_at=0;owner.save(&r).unwrap();
    owner.reconcile(&[]).unwrap();assert!(!cache.exists(),"unused cache did not converge to retirement: {}",owner.report().unwrap());
}

#[test]
fn legacy_unknown_operations_are_retained_without_publishing_or_removing_source() {
    let hub=Hub::new(|request| {
        assert_eq!(request["params"]["arguments"]["command"]["kind"],"inspect");
        Some(json!({"attempt":null,"operations":[{"state":"outcome_unknown"}],"handoff":{"phase":"none"}}))
    });
    let (cfg,ready,_)=fixture(&hub);let owner=Owner::open(&cfg).unwrap();
    let root=PathBuf::from(&cfg.workdir).join("legacy");fs::create_dir_all(&root).unwrap();fs::write(root.join("evidence"),"do not replay or delete").unwrap();
    let id=legacy::allocation_id("legacy",&root).unwrap();
    owner.save(&Resource {version:1,id:id.clone(),location:Location::Legacy {root:root.clone(),task:Some("BR#123".into())},phase:Phase::LegacyUnproved,observed_bytes:0,checked_at:0,retry_at:0,error:None,last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,class:None,quota_bytes:None,disposal_deadline:None}).unwrap();
    assert_eq!(owner.reconcile(&[]).unwrap().reclaimed_bytes,0);assert!(root.join("evidence").exists());
    assert!(owner.read(&id).unwrap().error.unwrap().contains("operation evidence"));
    drop(ready);let _=fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
}

#[test]
fn an_acknowledged_old_workspace_retires_after_restart_without_inspecting_or_mutating_a_new_attempt() {
    let t=ticket("old");let returned=attempt(&t);
    let hub=Hub::new(move |request| {
        assert_eq!(request["params"]["arguments"]["command"]["kind"],"receipt");
        assert!(request["params"]["arguments"]["command"]["target_command_id"].as_str().unwrap().ends_with("-finalize"));
        let Ownership::Attempt {ticket,host,generation,attempt_id}=&returned else {unreachable!()};
        Some(json!({"kind":"receipt_found","result":{"attempt":{"host":host,"session":ticket.session,"generation":generation,"attempt_id":attempt_id,"phase":"quiesced"}}}))
    });
    let (mut cfg,readiness,_)=fixture(&hub);let sandbox=Sandbox::new();cfg.workdir=sandbox.0.join("disk").to_string_lossy().into_owned();cfg.label=Some("host".into());
    let mut owner=sandbox.owner();owner.cfg=cfg.clone();ready(&owner);
    let a=owner.allocate(&t,None).unwrap();fs::write(a.root.join("tmp/old-output"),vec![4u8;8192]).unwrap();a.bind(&attempt(&t)).unwrap();let root=a.root.clone();drop(a);
    // Crash occurred after the server committed finalize but before local
    // release. The new task generation is deliberately absent from the reply.
    assert!(owner.reconcile(&[]).unwrap().reclaimed_bytes>0);assert!(!root.exists());
    drop(readiness);let _=fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
}

#[test]
fn a_legacy_standalone_build_cache_is_adopted_from_its_standard_disposal_marker() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let cache=PathBuf::from(&owner.cfg.workdir).join("old-standalone-target");fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("CACHEDIR.TAG"),"Signature: 8a477f597d28d172789f06886806bc55\n# Cargo cache\n").unwrap();
    fs::write(cache.join("compiled-object"),vec![5u8;512*1024]).unwrap();
    let status=owner.reconcile(&[]).unwrap();
    if cache.exists() {
        // Observe the decision made by this exact pass. A separate pre-probe
        // races short-lived non-dumpable test processes and is not authority.
        assert_eq!(status.reclaimed_bytes,0);
        assert!(owner.records().unwrap().iter().any(|r|r.error.as_ref().is_some_and(|error|error.contains("incomplete"))));
    } else {
        assert!(status.reclaimed_bytes>=512*1024);
    }
}

#[test]
fn disk_pressure_visits_one_released_allocation_before_the_legacy_backlog() {
    let sandbox = Sandbox::new();
    let owner = sandbox.owner();
    ready(&owner);
    for i in 0..BATCH {
        let id = format!("legacy-{i}");
        let path = sandbox.0.join(&id);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("unpublished-input"), "keep this").unwrap();
        owner.save(&Resource {
            version: 1, id, location: Location::Legacy { root: path, task: None },
            phase: Phase::LegacyUnproved, observed_bytes: 0, checked_at: 0, retry_at: 0, error: None, last_activity_at: 0, retained_value: None, adopted_from: None, reset_at: None, reset_reason: None, task_lineage: None, class: None, quota_bytes: None, disposal_deadline: None,
        }).unwrap();
    }
    let t = ticket("released-under-pressure");
    let a = owner.allocate(&t, None).unwrap();
    fs::write(a.root.join("cache/build-object"), vec![7u8; 256 * 1024]).unwrap();
    let root = a.root.clone();
    let id = a.id.clone();
    drop(a);
    owner.release(&released(&Ownership::Reservation { ticket: t })).unwrap();
    let mut record = owner.read(&id).unwrap();
    record.checked_at = now_ms();
    owner.save(&record).unwrap();
    assert!(matches!(owner.measure_with_limits(1, 0).unwrap().admission, Admission::Held { .. }));

    owner.reconcile(&[]).unwrap();
    assert!(!root.exists());
    // BR#14716 — under a held admission the pass is PRESSURE_BATCH wide (the
    // fair 4-per-30s width starved a 684-deep pending pile), so every legacy
    // record is visited this pass: each errors on its unpublished input and
    // is PRESERVED — the invariant this test pins is the released allocation
    // reclaimed first + no input silently discarded, not the visit width.
    let checked = (0..BATCH).filter(|i| owner.read(&format!("legacy-{i}")).unwrap().checked_at > 0).count();
    assert_eq!(checked, BATCH);
    for i in 0..BATCH {
        assert_eq!(fs::read_to_string(sandbox.0.join(format!("legacy-{i}/unpublished-input"))).unwrap(), "keep this");
    }
}

#[test]
fn unique_ignored_evidence_survives_while_its_disposable_build_cache_is_reclaimed() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);let t=ticket("ignored-evidence");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join(".gitignore"),".quality/\n").unwrap();fs::create_dir_all(a.work.join(".quality")).unwrap();
    fs::write(a.work.join(".quality/results"),"unique measurement evidence").unwrap();
    fs::write(a.root.join("cache/cargo/object"),vec![9u8;2*1024*1024]).unwrap();
    a.bind(&attempt(&t)).unwrap();let root=a.root.clone();let id=a.id.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    let status=owner.reconcile(&[]).unwrap();assert!(status.reclaimed_bytes>=2*1024*1024);
    assert!(!root.join("cache").exists());assert_eq!(fs::read_to_string(root.join("work/.quality/results")).unwrap(),"unique measurement evidence");
    assert!(owner.read(&id).unwrap().error.unwrap().contains("ignored input"));
}

// BR#23913 — the pressure reclaim ladder freed ZERO physical bytes on the
// 2026-11-30 park: two wedging classes, both receipt-backed.
#[test]
fn a_vanished_allocation_completes_its_removal_instead_of_erroring_forever_br23913() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);let t=ticket("br23913-vanished");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    // An unpublished local commit: retention holds the tree (the policy
    // hold), so the record is alive in the ladder when the tree vanishes.
    git(&a.work,&["commit","--allow-empty","-m","wip"]).unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    owner.reconcile(&[]).unwrap();
    assert!(root.exists());
    assert!(!matches!(owner.read(&id).unwrap().phase,Phase::Removed { .. }));
    // The tree vanishes out from under the journal (external removal,
    // swept trash, volume repair) — the live shape of records 667b…/75073f…:
    // every git leg spawn-ENOENTed ("os error 2") and the record re-armed a
    // 30s retry forever while the pending census counted it flat. The
    // journal must catch up, not churn.
    fs::remove_dir_all(&root).unwrap();
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"a vanished allocation completes");
    assert!(record.error.is_none(),"no spawn-ENOENT churn: {:?}",record.error);
    assert!(!root.exists());
}

#[test]
fn vanished_snapshot_paths_complete_a_partial_external_delete_br23913() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);let t=ticket("br23913-partial");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    // A record already inside the ladder whose captured snapshot dies
    // mid-flight (the work tree removed externally while the allocation
    // root lives): the value fences stand down for the vanished path so the
    // removal completes instead of spawn-ENOENTing on the stale snapshot.
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Reclaimable {snapshots:vec![Snapshot {path:work.clone()}]};
    record.last_activity_at=1;
    owner.save(&record).unwrap();
    fs::remove_dir_all(&work).unwrap();
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"partial delete completes");
    assert!(record.error.is_none(),"no stale-snapshot churn: {:?}",record.error);
    assert!(!root.exists());
}

#[test]
fn layers_and_dist_class_cache_sweeps_while_grace_holds_the_tree_br23913() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br23913-layers","type":"task","status":"todo","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    // The two live refusal classes, as their repositories declare them:
    // CI-built native layers (superpositional's .gitignore) and the
    // deploy-time webapp build output (bridge's committed [build] hook) —
    // plus a genuinely unique .env that must stay fenced.
    fs::write(source.join(".gitignore"),"layers/\ndist/\n.env\n").unwrap();
    fs::create_dir_all(source.join("packages/worker")).unwrap();
    fs::write(source.join("packages/worker/wrangler.toml"),"[build]\ncommand = \"cd ../webapp && vite build\"\n").unwrap();
    git(&source,&["add",".gitignore","packages/worker/wrangler.toml"]).unwrap();
    git(&source,&["commit","-m","Declare CI-built layers and the deploy-time dist"]).unwrap();
    let t=ticket("br23913-layers");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::create_dir_all(a.work.join("layers/duckdb")).unwrap();
    fs::write(a.work.join("layers/duckdb/native.dylib"),vec![7u8;2*1024*1024]).unwrap();
    fs::create_dir_all(a.work.join("packages/webapp/dist")).unwrap();
    fs::write(a.work.join("packages/webapp/dist/index.js"),vec![7u8;1024*1024]).unwrap();
    fs::write(a.work.join(".env"),"unique secret evidence").unwrap();
    let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();
    a.bind(&attempt(&t)).unwrap();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    // Expired tree, task open and routable: the BR#22672 grace holds the
    // TREE, but the class cache inside it is swept THIS pass — the circular
    // deadlock breaker (disk held by grace trees whose only "value" was
    // CI-recreatable cache, dispatch parked by the very disk it held).
    let status=owner.reconcile(&[]).unwrap();
    assert!(root.exists(),"grace holds the tree while the task can route back");
    assert!(!work.join("layers/duckdb/native.dylib").exists(),"the layers cache is reclaimed under grace");
    assert!(!work.join("packages/webapp/dist/index.js").exists(),"the dist build output is reclaimed under grace");
    assert_eq!(fs::read_to_string(work.join(".env")).unwrap(),"unique secret evidence");
    let record=owner.read(&id).unwrap();
    assert!(record.retained_value.as_deref().unwrap_or("").contains("task-liveness grace"),"grace signal recorded: {:?}",record.retained_value);
    assert!(record.error.is_none(),"class cache no longer churns the fence: {:?}",record.error);
    assert!(status.reclaimed_bytes>=3*1024*1024,"physical bytes freed under the grace hold: {}",status.reclaimed_bytes);
}

#[test]
fn bridge_build_output_reclamation_preserves_drafts_and_unknown_inputs() {
    let sandbox = Sandbox::new();
    let owner = sandbox.owner();
    ready(&owner);
    let source = crate::checkpoint::tests::init(&sandbox.0);
    fs::create_dir_all(source.join("packages/worker")).unwrap();
    fs::create_dir_all(source.join("packages/cli")).unwrap();
    fs::write(source.join("packages/cli/Cargo.toml"), "[package]\nname = \"bridge-cli\"\n").unwrap();
    fs::write(source.join(".gitignore"), ".kb-bundle/\n.quality/\npackages/cli/target/\n").unwrap();
    fs::write(source.join("packages/worker/package.json"), r#"{"name":"bridge-worker","scripts":{"test":"wrangler deploy --dry-run --outdir ../../.kb-bundle"}}"#).unwrap();
    git(&source, &["add", ".gitignore", "packages/worker/package.json", "packages/cli/Cargo.toml"]).unwrap();
    git(&source, &["commit", "-m", "Declare the reproducible worker output"]).unwrap();

    for case in ["generated", "extra-input", "staged-input"] {
        let t = ticket(&format!("worker-bundle-{case}"));
        let a = owner.allocate(&t, Some(source.to_str().unwrap())).unwrap();
        let work = a.work.clone();
        let bundle = work.join(".kb-bundle");
        let target = work.join("packages/cli/target");
        fs::create_dir_all(&target).unwrap();
        if case != "extra-input" {
            fs::write(target.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
        }
        fs::write(target.join("build-output"), "reproducible only if the cache is marked").unwrap();
        fs::create_dir_all(&bundle).unwrap();
        fs::write(bundle.join("README.md"), r#"This folder contains the built output assets for the worker "bridge" generated at 2026-11-09T09:00:00Z."#).unwrap();
        fs::write(bundle.join("index.js"), vec![b'x'; 128 * 1024]).unwrap();
        if case == "extra-input" {
            fs::write(bundle.join("handwritten-note"), "unique input").unwrap();
        }
        if case == "staged-input" {
            git(&work, &["add", "--force", ".kb-bundle/index.js", "packages/cli/target/build-output"]).unwrap();
            fs::write(bundle.join("index.js"), "unpublished edits to a staged input").unwrap();
        }
        fs::create_dir_all(work.join(".quality")).unwrap();
        fs::write(work.join(".quality/results"), "unique evidence").unwrap();
        let owner_attempt = attempt(&t);
        a.bind(&owner_attempt).unwrap();
        drop(a);
        owner.release(&released(&owner_attempt)).unwrap();
        owner.reconcile(&[]).unwrap();
        assert_eq!(bundle.exists(), case != "generated");
        assert_eq!(target.exists(), case != "generated");
        assert_eq!(fs::read_to_string(work.join(".quality/results")).unwrap(), "unique evidence");
        if case == "extra-input" {
            assert_eq!(fs::read_to_string(bundle.join("handwritten-note")).unwrap(), "unique input");
        }
        if case == "staged-input" {
            assert_eq!(fs::read_to_string(bundle.join("index.js")).unwrap(), "unpublished edits to a staged input");
        }
    }
}

#[test]
fn ignored_evidence_arriving_before_removal_is_rechecked() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);let t=ticket("late-ignored");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join(".gitignore"),".secret-output\n").unwrap();
    fs::write(a.work.join(".secret-output"),"new unique evidence").unwrap();
    let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);
    let mut record=owner.read(&id).unwrap();record.phase=Phase::Reclaimable {snapshots:vec![Snapshot {path:work}]};owner.save(&record).unwrap();
    assert_eq!(owner.reconcile(&[]).unwrap().reclaimed_bytes,0);
    assert_eq!(fs::read_to_string(root.join("work/.secret-output")).unwrap(),"new unique evidence");
    assert!(owner.read(&id).unwrap().error.unwrap().contains("ignored input"));
}

#[test]
fn completed_resource_history_is_cold_and_cannot_resurrect_a_claim() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("completed");let a=owner.allocate(&t,None).unwrap();let id=a.id.clone();let root=a.root.clone();drop(a);
    owner.release(&released(&Ownership::Reservation {ticket:t.clone()})).unwrap();owner.reconcile(&[]).unwrap();
    assert!(!root.exists());assert!(!owner.file(&id).exists());assert!(owner.archive_file(&id).exists());
    let before=fs::read(owner.archive_file(&id)).unwrap();
    for n in 0..256 {
        let name=format!("historical-{n}");
        owner.save(&Resource {version:1,id:name,location:Location::Legacy {root:sandbox.0.join("gone"),task:None},phase:Phase::Removed {reclaimed_bytes:0,at:1},observed_bytes:0,checked_at:0,retry_at:0,error:None,last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,class:None,quota_bytes:None,disposal_deadline:None}).unwrap();
    }
    assert!(owner.records().unwrap().is_empty(),"completed history must not be scanned/rewritten as active work");
    owner.reconcile(&[]).unwrap();assert_eq!(fs::read(owner.archive_file(&id)).unwrap(),before);
    assert!(owner.allocate(&t,None).is_err(),"archival cannot grant a second use of an old claim");
    assert!(matches!(owner.read(&id).unwrap().phase,Phase::Removed { .. }));
}

#[cfg(target_os="linux")]
#[test]
fn an_unrelated_real_non_dumpable_daemon_does_not_own_a_released_execution_workspace() {
    use std::io::BufRead;
    struct Daemon(std::process::Child);
    impl Drop for Daemon {fn drop(&mut self) {let _=self.0.kill();let _=self.0.wait();}}
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let mut daemon=Daemon(Command::new("python3").args(["-c","import ctypes,time; assert ctypes.CDLL(None).prctl(4,0,0,0,0)==0; print('ready',flush=True); time.sleep(60)"])
        .current_dir(&sandbox.0).stdout(std::process::Stdio::piped()).spawn().unwrap());
    let mut ready_line=String::new();std::io::BufReader::new(daemon.0.stdout.take().unwrap()).read_line(&mut ready_line).unwrap();assert_eq!(ready_line.trim(),"ready");
    let t=ticket("fenced-with-private-daemon");let a=owner.allocate(&t,None).unwrap();fs::write(a.root.join("tmp/object"),vec![2u8;8192]).unwrap();
    a.bind(&attempt(&t)).unwrap();let root=a.root.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    assert!(owner.reconcile(&[]).unwrap().reclaimed_bytes>=8192);assert!(!root.exists());
    assert!(daemon.0.try_wait().unwrap().is_none(),"reconciliation must not stop the unrelated daemon");
}

#[test]
fn admission_sampling_reproofs_a_stale_proof_from_the_cached_inventory_without_touching_records() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("sampled");let a=owner.allocate(&t,None).unwrap();fs::write(a.work.join("active-input"),"keep").unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();drop(a);
    owner.reconcile(&[]).unwrap();
    let cached=owner.status().unwrap();assert!(cached.admissible_bytes.is_some());
    let record_before=owner.read(&id).unwrap();
    // BR#19262 live shape: the full pass (du per record) crawls for minutes
    // while dispatch keeps asking; the only proof on disk ages past the 120s
    // window and the owner holds admission with 107 GiB actually free. The
    // bounded sampler must refresh the proof from the cached inventory alone.
    let mut stale=cached.clone();stale.observed_at=now_ms().saturating_sub(121_000);stale.admission=Admission::Held { reason:"aged out".into() };
    journal::write_file(&owner.ledger.join("status.json"),&serde_json::to_vec(&stale).unwrap()).unwrap();
    assert!(matches!(owner.admission(),Admission::Held {..}),"the aged proof must hold first (precondition)");
    let sampled=owner.refresh_admission_with(u64::MAX,0).unwrap();
    assert!(matches!(sampled.admission,Admission::Ready));
    assert!(now_ms().saturating_sub(sampled.observed_at)<5_000,"sampling must produce a fresh proof");
    assert_eq!(sampled.admissible_bytes,cached.admissible_bytes,"the sampler reuses the last full inventory, it never re-measures");
    assert_eq!(sampled.budget_bytes,cached.budget_bytes);
    assert_eq!(serde_json::to_value(owner.read(&id).unwrap()).unwrap(),serde_json::to_value(record_before).unwrap(),"sampling is not a ladder step: the in-use record is untouched");
    assert!(matches!(owner.admission(),Admission::Ready),"a fresh proof reopens admission");
}

#[test]
fn admission_sampling_fails_closed_and_never_fabricates_a_proof() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();
    // No proof at all: the sampler cannot conjure an inventory out of nothing.
    assert!(owner.refresh_admission_with(u64::MAX,0).is_err());
    ready(&owner);
    let path=owner.ledger.join("status.json");
    let mut legacy:serde_json::Value=serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("admissible_bytes");
    fs::write(&path,legacy.to_string()).unwrap();
    let error=owner.refresh_admission_with(u64::MAX,0).unwrap_err();
    assert!(error.contains("not yet been measured"),"{error}");
    // A corrupt proof fails closed too — and in EVERY failure the previous
    // proof file is left exactly as it was.
    fs::write(&path,b"{").unwrap();
    assert!(owner.refresh_admission_with(u64::MAX,0).is_err());
    assert_eq!(fs::read(&path).unwrap(),b"{");
}

#[test]
fn admission_sampling_holds_under_genuine_pressure_but_never_advances_the_reclaim_ladder() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("pressured");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.root.join("cache/object"),vec![7u8;64*1024]).unwrap();
    a.bind(&attempt(&t)).unwrap();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    let baseline=owner.reconcile(&[]).unwrap();
    assert!(matches!(baseline.admission,Admission::Ready),"fixture precondition: an empty workspace is admissible");
    let t2=ticket("pending");let b=owner.allocate(&t2,Some(source.to_str().unwrap())).unwrap();configure(&b.work,&sandbox.0);
    fs::write(b.root.join("cache/other"),vec![3u8;32*1024]).unwrap();
    b.bind(&attempt(&t2)).unwrap();let id2=b.id.clone();let root2=b.root.clone();drop(b);
    owner.release(&released(&attempt(&t2))).unwrap();
    // Genuine pressure: a one-byte budget holds admission on the cached
    // inventory while the disk floor holds independently of it. (The held
    // proof also pauses new allocations — the sampler gates them exactly like
    // the full pass does.)
    let held=owner.refresh_admission_with(1,0).unwrap();
    let Admission::Held { reason }=&held.admission else { panic!("expected held under a one-byte budget") };
    assert!(reason.contains("reclamation continues"),"{reason}");
    assert!(matches!(owner.refresh_admission_with(u64::MAX,u64::MAX).unwrap().admission,Admission::Held {..}),"the disk floor is a hard safety independent of the budget");
    // The sampler is not a reclamation owner: a pending retirement survives
    // it byte-for-byte, with no removal receipt written behind the ladder's
    // back.
    assert!(root2.exists(),"sampling must not retire a pending resource");
    assert!(!matches!(owner.read(&id2).unwrap().phase,Phase::Removed { .. }));
    assert!(fs::read_dir(owner.ledger.join("removals")).map(|entries| entries.filter_map(|e| e.ok()).all(|e| {
        let receipt:Removal=serde_json::from_slice(&fs::read(e.path()).unwrap()).unwrap();
        receipt.resource_id!=id2
    })).unwrap_or(true),"no removal receipt may be written by sampling");
    assert!(matches!(owner.status().unwrap().admission,Admission::Held {..}));
    // The full reconcile pass remains the sole ladder owner.
    owner.reconcile(&[]).unwrap();
    assert!(!root2.exists());
    assert!(matches!(owner.read(&id2).unwrap().phase,Phase::Removed { .. }));
}

// BR#14525 — worktree affinity: a retry generation adopts the SAME EXISTING
// worktree of its task's prior (quiesced, released, in-TTL) generation, with
// the inherited state assessed for the resume protocol; the re-keyed record
// preserves the directory (moving a git worktree breaks its link).
#[test]
fn affinity_adopts_a_quiesced_prior_worktree_and_assesses_inherited_state() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let first=Ticket { task_id:"BR#42".into(), session:"gen-1".into() };
    let a=owner.allocate(&first,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    let root=a.root.clone();let work=a.work.clone();
    a.bind(&attempt(&first)).unwrap();drop(a);
    fs::write(work.join("tracked"),"generation-1 WIP\n").unwrap();
    owner.release(&released(&attempt(&first))).unwrap();
    // The dirty released tree is held by the explicit retention policy, not
    // error churn: stays Released as the adoptable value signal.
    owner.reconcile(&[]).unwrap();
    let old_id=journal::stable_key(&[&first.task_id,&first.session]);
    let record=owner.read(&old_id).unwrap();
    assert!(matches!(record.phase,Phase::Released { .. }));
    assert!(record.retained_value.as_deref().is_some_and(|s| s.contains("unpublished worktree value")),"value signal missing: {:?}",record.retained_value);
    assert!(record.error.is_none(),"retention is policy, not error churn");
    assert!(fs::read_to_string(work.join("tracked")).unwrap().contains("generation-1"));
    // The next generation adopts in place.
    let second=Ticket { task_id:"BR#42".into(), session:"gen-2".into() };
    let b=owner.allocate(&second,Some(source.to_str().unwrap())).unwrap();
    assert_eq!(b.root,root,"adoption must resume the SAME worktree");
    assert!(b.adopted.as_deref().is_some_and(|s| s.contains("uncommitted")),"resume prompt needs the inherited assessment: {:?}",b.adopted);
    assert_eq!(journal::stable_key(&[&second.task_id,&second.session]),b.id);
    let adopted=owner.read(&b.id).unwrap();
    assert!(matches!(adopted.phase,Phase::InUse {owner:Ownership::Reservation {ref ticket,..}} if ticket.session=="gen-2"));
    assert_eq!(adopted.adopted_from.as_deref(),Some(old_id.as_str()));
    assert!(!owner.file(&old_id).exists(),"the re-keyed record must not keep its old live file");
    let receipt:Resource=serde_json::from_slice(&fs::read(owner.archive_file(&old_id)).unwrap()).unwrap();
    assert!(matches!(receipt.phase,Phase::Removed { .. }),"the pre-adoption record survives as the adoption receipt");
    // The adoption binds to the new generation's attempt and the WIP survives.
    b.bind(&attempt(&second)).unwrap();
    assert!(fs::read_to_string(work.join("tracked")).unwrap().contains("generation-1"));
    assert_eq!(owner.active_paths_for_task("BR#42").unwrap(),vec![work.clone()]);
}

// BR#25199 — the adopt path re-creates the ephemeral class exactly like
// allocation: exit-time disposal (BR#24611 §5.2) strips tmp/logs from a
// Released record, and the prior re-key checked only work/.git — so every
// repeat-card generation adopted a workspace whose logs/ was gone and the
// 1s status publisher's first output.jsonl write died ENOENT
// (status_io_failed → acp_startup_interrupt, the churn storm).
#[test]
fn adoption_recreates_the_disposed_ephemeral_class_and_the_status_write_succeeds() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let first=Ticket { task_id:"BR#25199".into(), session:"gen-1".into() };
    let a=owner.allocate(&first,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    let root=a.root.clone();let work=a.work.clone();
    a.bind(&attempt(&first)).unwrap();drop(a);
    assert!(root.join("logs").exists() && root.join("tmp").exists(),"allocation created the ephemeral class");
    owner.release(&released(&attempt(&first))).unwrap();
    // BR#24611 §5.2 exit-time disposal removed the ephemeral class — the
    // exact BR#17915 workspace state every repeat card adopts today.
    assert!(!root.join("logs").exists(),"precondition: exit disposal removed logs/");
    assert!(!root.join("tmp").exists(),"precondition: exit disposal removed tmp/");
    assert!(work.join(".git").exists(),"precondition: the worktree survives for the candidate check");
    // The next generation adopts the SAME workspace — with the class back.
    let second=Ticket { task_id:"BR#25199".into(), session:"gen-2".into() };
    let b=owner.allocate(&second,Some(source.to_str().unwrap())).unwrap();
    assert_eq!(b.root,root,"the repeat card adopts the SAME workspace");
    assert!(root.join("logs").exists() && root.join("tmp").exists(),"adoption must re-create the disposed ephemeral class");
    // The exact defect surface: the status publisher's first output persist
    // (the real worker_session writer, parent dirs included) succeeds.
    super::super::worker_session::persist_output_line(&root.join("logs/output.jsonl"),"generation-2 first line").unwrap();
    assert!(fs::read_to_string(root.join("logs/output.jsonl")).unwrap().contains("generation-2 first line"));
}

// BR#14525 — affinity is a PREFERENCE, never a pin: past the TTL the tree is
// no longer adoptable and a fresh allocation starts elsewhere; the retained
// tree's hold ends (never a silent wipe — the fences still govern removal).
#[test]
fn expired_affinity_starts_fresh_and_ends_the_retention_hold() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"BR#42","type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let first=Ticket { task_id:"BR#42".into(), session:"gen-1".into() };
    let a=owner.allocate(&first,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    let root=a.root.clone();let work=a.work.clone();
    a.bind(&attempt(&first)).unwrap();drop(a);
    fs::write(work.join("tracked"),"stale WIP\n").unwrap();
    owner.release(&released(&attempt(&first))).unwrap();
    let old_id=journal::stable_key(&[&first.task_id,&first.session]);
    let mut record=owner.read(&old_id).unwrap();
    record.last_activity_at=now_ms().saturating_sub(worktree_ttl().as_millis() as u64).saturating_sub(1);
    owner.save(&record).unwrap();
    let second=Ticket { task_id:"BR#42".into(), session:"gen-2".into() };
    let b=owner.allocate(&second,Some(source.to_str().unwrap())).unwrap();
    assert_ne!(b.root,root,"expired affinity must fall back to a fresh worktree");
    assert!(b.adopted.is_none());
    // BR#22672: the expired hold ends through the recorded reset — the task
    // is closed, so the stale tree is discarded WITH a receipt. The deletion
    // authority is the receipt (age alone never was authority); what the
    // receipt records is exactly the WIP the old fences used to retain.
    owner.reconcile(&[]).unwrap();
    let expired=owner.read(&old_id).unwrap();
    assert!(matches!(expired.phase,Phase::Removed { .. }),"expired affinity with a closed task is discarded");
    assert!(expired.retained_value.is_none(),"the retention signal ended");
    assert!(expired.reset_at.is_some(),"the recorded reset is the hold's exit");
    let receipt:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("discards").join(format!("{old_id}.json"))).unwrap()).unwrap();
    assert!(receipt["repositories"][0]["dirty_paths"].as_array().is_some_and(|paths| paths.iter().any(|p| p.as_str().is_some_and(|p| p.ends_with("tracked")))),"the discarded WIP is recorded in the receipt, not silently lost");
}

// BR#14525 — a clean, published done tree reclaims immediately (task done),
// while a dirty tree inside the TTL stays adoptable; adoption clears the
// value signal as the next generation takes over.
#[test]
fn done_trees_reclaim_while_dirty_trees_stay_adoptable_until_taken() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let done=Ticket { task_id:"BR#90".into(), session:"gen-1".into() };
    let a=owner.allocate(&done,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&done)).unwrap();
    let done_root=a.root.clone();drop(a);
    owner.release(&released(&attempt(&done))).unwrap();
    let dirty=Ticket { task_id:"BR#91".into(), session:"gen-1".into() };
    let b=owner.allocate(&dirty,Some(source.to_str().unwrap())).unwrap();configure(&b.work,&sandbox.0);
    let dirty_root=b.root.clone();let dirty_work=b.work.clone();
    b.bind(&attempt(&dirty)).unwrap();drop(b);
    fs::write(dirty_work.join("tracked"),"precious WIP\n").unwrap();
    owner.release(&released(&attempt(&dirty))).unwrap();
    owner.reconcile(&[]).unwrap();
    assert!(!done_root.exists(),"a clean published done tree is not retained by policy");
    assert!(dirty_root.exists(),"a dirty tree inside the TTL is the adoptable value");
    let next=Ticket { task_id:"BR#91".into(), session:"gen-2".into() };
    let c=owner.allocate(&next,Some(source.to_str().unwrap())).unwrap();
    assert_eq!(c.root,dirty_root);
    let adopted=owner.read(&c.id).unwrap();
    assert!(adopted.retained_value.is_none(),"adoption clears the value signal");
}

#[test]
fn recorded_discard_frees_expired_unpublished_trees_when_the_task_closed() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22634-discard","type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22634-discard");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    fs::write(work.join("tracked"),"unique unpublished value").unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    // Task closed on the hub (BR#22672: recorded discard): the durable
    // receipt is BR#14525's reset — the ladder reclaims the bytes, nothing
    // is published anywhere, and the receipt remembers what was lost.
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"expired tree with a closed task was reclaimed");
    assert!(record.reset_at.is_some(),"recorded-reset marker missing");
    assert!(record.reset_reason.as_deref().unwrap_or("").contains("closed"),"reset reason carries the liveness verdict");
    assert!(!root.exists(),"allocation root removed");
    let receipt:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("discards").join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(receipt["resource_id"],id.as_str());
    assert_eq!(receipt["task"],"br22634-discard");
    assert_eq!(receipt["session"],format!("session-br22634-discard"));
    let inventory=&receipt["repositories"][0];
    assert!(inventory["dirty_paths"].as_array().is_some_and(|paths| paths.iter().any(|p| p.as_str().is_some_and(|p| p.ends_with("tracked")))),"receipt inventory lists the lost WIP file: {receipt}");
    assert!(inventory["head"].as_str().is_some(),"receipt records the HEAD the tree died on");
    // The value fences stood down BY CONTENT: the receipt exists, matches the
    // record, and is the only reason the removal could proceed.
    assert!(owner.reset_proof(&record),"reset proof verifies the receipt file");
    let mut stale=record.clone();stale.id="other".into();
    assert!(!owner.reset_proof(&stale),"a receipt for another resource is not deletion authority");
}

#[test]
fn task_liveness_grace_retains_expired_trees_while_the_task_is_open_and_routable() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22634-grace","type":"task","status":"todo","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22634-grace");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    fs::write(work.join("tracked"),"adoptable WIP").unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    // BR#22672 grace: the TTL expired, but the task is open and unclaimed —
    // it can still be routed back to this host, so the tree stays the
    // adoptable value signal (no error, no discard, clock refreshed).
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(root.exists(),"open task: the expired tree is retained by grace");
    assert!(record.retained_value.as_deref().unwrap_or("").contains("task-liveness grace"),"grace signal recorded");
    assert!(record.last_activity_at>1,"grace refreshes the affinity clock so adoption can still re-key the tree");
    assert!(record.error.is_none(),"grace is a policy hold, not an error");
    assert!(record.reset_at.is_none(),"no discard receipt while the task can route back");
    // The routing proof: a NEW claim on this task adopts the SAME worktree.
    let next=Ticket { task_id:"br22634-grace".into(), session:"gen-2".into() };
    let c=owner.allocate(&next,Some(source.to_str().unwrap())).unwrap();
    assert_eq!(c.root,root,"a new claim routes back to the retained worktree");
}

#[test]
fn a_foreign_claim_discards_the_stale_worktree() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22634-foreign","type":"task","status":"in_progress","meta":{"session":"dispatch-elsewhere"}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22634-foreign");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    fs::write(work.join("tracked"),"stale WIP").unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    // BR#22672: another machine picked the task up — this worktree is not
    // the live line, so it is marked for deletion (with the receipt).
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"a foreign claim discards the stale tree");
    assert!(record.reset_reason.as_deref().unwrap_or("").contains("not the live line"),"reset reason names the foreign claim");
    assert!(!root.exists(),"allocation root removed");
}

#[test]
fn hub_unreachability_never_discards_expired_wip() {
    let sandbox=Sandbox::new();let owner=sandbox.owner(); // 127.0.0.1:1: refused instantly
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22634-unreachable");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    fs::write(work.join("tracked"),"unpublished").unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    // The liveness verdict is UNKNOWN when the hub cannot answer: the
    // worktree is retained (the error surfaces for retry), never discarded
    // on a failed probe.
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(record.error.as_deref().unwrap_or("").contains("task liveness unavailable"),"liveness failure surfaces on the record");
    assert!(record.reset_at.is_none(),"no receipt without a liveness verdict");
    assert_source_not_removed(&owner,&id,&root);
}

// BR#22672 — the pile's measured mass was NOT git-dirty trees: retention is
// porcelain-blind to ignored evidence, so clean+published trees carrying
// unique ignored files route Reclaim → ladder → fence refusal forever. The
// value-fence gate is their exit: refusal + expired + closed task → the
// receipt (which inventories exactly that ignored evidence) waives the fence.
#[test]
fn ignored_evidence_records_a_discard_receipt_when_the_task_closed() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22672-ignored","type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    // A committed ignore rule: the work tree reads CLEAN to porcelain while
    // carrying unique ignored evidence — the host pile's exact shape (650
    // records / 148 GiB porcelain-blind to their own evidence).
    fs::write(source.join(".gitignore"),".env\n").unwrap();
    git(&source,&["add",".gitignore"]).unwrap();
    git(&source,&["commit","-m","Declare local env evidence ignored"]).unwrap();
    let t=ticket("br22672-ignored");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    // Ignored evidence: invisible to porcelain, not disposable by class.
    fs::write(work.join(".env"),"unique local secret evidence").unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"ignored-evidence tree with a closed task is discarded, not wedged at the fence");
    assert!(record.reset_at.is_some(),"the gate wrote the recorded reset");
    assert!(!root.exists(),"allocation root removed");
    let receipt:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("discards").join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(receipt["task"],"br22672-ignored","receipt attributes the discard to the task");
    assert!(receipt["repositories"][0]["ignored_evidence"].as_array().is_some_and(|paths| paths.iter().any(|p| p.as_str().is_some_and(|p| p.ends_with(".env")))),"the ignored evidence is preserved in the receipt: {:?}",receipt);
}

#[test]
fn the_value_fence_gate_graces_an_open_task_with_ignored_evidence() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22672-gate-grace","type":"task","status":"todo","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    // Committed ignore rule: porcelain-clean tree carrying ignored evidence
    // (the fence refusal class the gate routes at arm 1).
    fs::write(source.join(".gitignore"),".env\n").unwrap();
    git(&source,&["add",".gitignore"]).unwrap();
    git(&source,&["commit","-m","Declare local env evidence ignored"]).unwrap();
    let t=ticket("br22672-gate-grace");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    fs::write(work.join(".env"),"adoptable ignored evidence").unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    // The fence refused an EXPIRED tree, but the task is open and routable:
    // grace, not a receipt — the same BR#22672 ruling, applied at the gate.
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(root.exists(),"open task: the gate holds the refused tree by grace");
    assert!(record.retained_value.as_deref().unwrap_or("").contains("task-liveness grace"),"gate grace signal recorded: {:?}",record.retained_value);
    assert!(record.last_activity_at>1,"the gate refreshes the affinity clock");
    assert!(record.error.is_none(),"grace is a policy hold, not an error: {:?}",record.error);
    assert!(record.reset_at.is_none(),"no receipt while the task can route back");
}

// BR#22672 — retention must SEE local refs outside HEAD (the 570-record
// Removing pile was exactly this class passing the shallow check).
#[test]
fn local_refs_outside_head_are_a_retention_signal() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22672-refs","type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22672-refs");let a=owner.allocate(&t,None).unwrap();
    let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);
    owner.release(&released(&Ownership::Reservation {ticket:t})).unwrap();
    // A standalone clone — the stuck pile's legacy shape: .git is a
    // directory, so the tree's local refs die with it. Clean porcelain,
    // published HEAD, but a side ref the ladder's fence refuses — and
    // retention now sees it too.
    fs::remove_dir_all(&work).unwrap();
    git(&sandbox.0,&["clone",source.to_str().unwrap(),work.to_str().unwrap()]).unwrap();
    configure(&work,&sandbox.0);
    let tree=git(&work,&["rev-parse","HEAD^{tree}"]).unwrap();
    let side=git(&work,&["commit-tree",&tree,"-m","side work"]).unwrap();
    git(&work,&["update-ref","refs/heads/side",&side]).unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"local-refs tree with a closed task is discarded through the Yield path");
    let receipt:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("discards").join(format!("{id}.json"))).unwrap()).unwrap();
    assert!(receipt["repositories"][0]["local_refs"].as_array().is_some_and(|refs| refs.iter().any(|r| r["reference"]=="refs/heads/side")),"the side ref is preserved in the receipt");
    assert!(!root.exists(),"allocation root removed");
}

// BR#22672 — records already inside the ladder (the live Removing pile)
// lost their owner with the Released phase. The lineage captured at release
// keeps the gate's liveness query and the receipt's attribution working.
#[test]
fn a_mid_ladder_record_routes_through_its_lineage() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22672-lineage","type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22672-lineage");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    fs::write(work.join("tracked"),"mid-ladder unpublished value").unwrap();
    // Force the record into the ladder, past Released, as the stuck pile is.
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Reclaimable { snapshots: vec![Snapshot { path: work.clone() }] };
    record.last_activity_at=1;
    assert!(record.task_lineage.is_some(),"release captured the task lineage");
    owner.save(&record).unwrap();
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"the fence refusal routed through the gate to a receipt");
    assert!(record.reset_reason.as_deref().unwrap_or("").contains("task-liveness gone"),"the gate's reset reason carries the verdict");
    let receipt:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("discards").join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(receipt["task"],"br22672-lineage","the receipt attributes via the lineage, not the phase");
    assert!(receipt["repositories"][0]["dirty_paths"].as_array().is_some_and(|paths| paths.iter().any(|p| p.as_str().is_some_and(|p| p.ends_with("tracked")))),"the dirty inventory is preserved");
    assert!(!root.exists(),"allocation root removed");
}

// BR#22634 — measured on the gateway: 1,179 never-visited records sat at
// the head of the fair LRU (checked_at=0 sorted FIRST) while 1,632 aged
// records waited behind them, so live dispatch's fresh turnover starved
// the backlog and the pile could only drain at the ENOSPC brink. A record
// with no visit history is NEWEST, not oldest: the aged, actionable
// backlog gets the visit budget.
#[test]
fn the_fair_pass_visits_the_aged_backlog_before_never_visited_records() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        let id=request["params"]["arguments"]["id"].as_str().unwrap_or("").to_string();
        Some(json!({"id":id,"type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let mut ids=Vec::new();
    for n in 0..4 {
        let t=ticket(&format!("br22634-fair-{n}"));let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
        a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
        fs::write(work.join("tracked"),"aged expired value").unwrap();
        let mut record=owner.read(&id).unwrap();record.last_activity_at=1;record.checked_at=1;owner.save(&record).unwrap();
        ids.push(id);
    }
    // The fresh record: released moments ago, never visited.
    let fresh=ticket("br22634-fresh");let a=owner.allocate(&fresh,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&fresh)).unwrap();let fresh_id=a.id.clone();drop(a);owner.release(&released(&attempt(&fresh))).unwrap();
    owner.reconcile(&[]).unwrap();
    // The aged, expired, closed-task records drained this pass — the
    // visit budget reached the backlog, not the turnover.
    for id in &ids {
        let record=owner.read(id).unwrap();
        assert!(matches!(record.phase,Phase::Removed { .. }),"aged expired record {id} drained this pass");
    }
    // The fresh record was not visited while aged work waited.
    let record=owner.read(&fresh_id).unwrap();
    assert_eq!(record.checked_at,0,"never-visited records are newest, not oldest");
    assert!(matches!(record.phase,Phase::Released { .. }),"the fresh record stays released and unassessed");
}

// Pre-lineage ladder records (the existing stuck pile) have no ticket to
// consult: liveness is UNKNOWN at the gate and the refusal stands — the
// conservative exit, never a blind discard.
#[test]
fn pre_lineage_ladder_records_stay_retained() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br22672-pre","type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22672-pre");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    fs::write(work.join("tracked"),"pre-lineage unpublished value").unwrap();
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Reclaimable { snapshots: vec![Snapshot { path: work.clone() }] };
    record.last_activity_at=1;
    record.task_lineage=None; // the pre-existing pile shape
    owner.save(&record).unwrap();
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(record.error.as_deref().unwrap_or("").contains("no task lineage"),"the conservative exit surfaces the missing lineage");
    assert!(record.reset_at.is_none(),"no receipt without a routable task identity");
    assert_source_not_removed(&owner,&id,&root);
}

#[test]
fn a_failed_record_save_still_leaves_a_fresh_status_proof() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br22634-save-failure");let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let work=a.work.clone();drop(a);owner.release(&released(&attempt(&t))).unwrap();
    git(&work,&["remote","set-url","origin",sandbox.0.join("unavailable.git").to_str().unwrap()]).unwrap();
    fs::write(work.join("tracked"),"unpublished").unwrap();
    let mut record=owner.read(&id).unwrap();record.last_activity_at=1;owner.save(&record).unwrap();
    let before=owner.status().unwrap().observed_at;
    // BR#22634 incident shape: the record's journal save hits a full volume
    // (no reserve to draw). The pass must still run `measure` so admission
    // is re-proved and the sampler keeps dispatch unfenced.
    super::super::attempt_journal::arm_write_fault(owner.ledger.join(format!("{id}.json")));
    assert!(owner.reconcile(&[]).is_err(),"the failed journal save surfaces after measure");
    assert!(owner.status().unwrap().observed_at>before,"measure re-proved admission after the failed save");
    super::super::attempt_journal::disarm_write_fault(&owner.ledger.join(format!("{id}.json")));
}

#[test]
fn absorbing_budget_stall_escalates_bounded_and_reverts_when_the_overage_clears() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    // BR#6992 live shape: an in-use allocation over a tiny budget. Nothing
    // advances (the ladder owes nothing while the record is InUse), every
    // full pass re-measures byte-identical counters — the frozen deadlock
    // that starved the gateway for 5+ hours on 2026-11-27.
    let t=ticket("parked");let a=owner.allocate(&t,None).unwrap();
    fs::write(a.work.join("wip"),vec![0u8;64*1024]).unwrap();
    let budget=1u64;
    let measure=|owner:&Owner| owner.measure_with_limits_bounded(budget,0,0,0).unwrap();
    // The settling pass: the byte state is in place. The clock's START is
    // host-dependent and deliberately unasserted: on a warm HOME the
    // ready() status already carries the shared gateway lifecycle root's
    // evidence bytes, so the baseline is a RISE (a rise is not repayment —
    // it counts, clock 1); on a fresh HOME that root does not exist yet,
    // ready()'s admissible is 0 (du of a missing dir is 0) and the
    // baseline legitimately starts the clock at 0. The contract under
    // proof is the climb: every FROZEN pass after the settling one climbs
    // by exactly one, and the grant lands at exactly STALL_PASSES.
    let baseline=measure(&owner);
    assert!(matches!(baseline.admission,Admission::Held {..}));
    let mut prev=baseline.stall_passes;
    let mut granted=None;
    for _ in 0..(STALL_PASSES+2) {
        let status=measure(&owner);
        if status.escalation.is_some() { granted=Some(status); break; }
        assert_eq!(status.stall_passes,prev+1,"a frozen pass climbs the proof by exactly one");
        assert!(matches!(status.admission,Admission::Held {..}));
        assert!(status.wedge.is_none(),"not wedged before the proof bar");
        prev=status.stall_passes;
    }
    let grant=granted.expect("a proven absorbing stall escalates the budget");
    assert_eq!(grant.stall_passes,STALL_PASSES);
    let escalation=grant.escalation.as_ref().expect("a proven absorbing stall escalates the budget");
    assert_eq!(escalation.from_bytes,budget);
    assert_eq!(escalation.to_bytes,grant.admissible_bytes.unwrap().saturating_add(ESCALATION_SLACK),"the grant is bounded to one slack above the stalled total");
    assert!(matches!(grant.admission,Admission::Ready),"the escalation re-opens dispatch");
    // Durable and honoured: the sampler (no du, no stall counting) evaluates
    // admission against the escalated budget while the overage persists.
    let sampled=owner.refresh_admission_with(budget,0).unwrap();
    assert!(matches!(sampled.admission,Admission::Ready),"the sampler honours the escalation");
    assert_eq!(sampled.escalation,grant.escalation);
    assert!(matches!(owner.refresh_admission_with(budget,u64::MAX).unwrap().admission,Admission::Held {..}),"the disk floor stays the hard safety even while escalated");
    // A later full pass carries the escalation while the overage persists.
    assert_eq!(measure(&owner).escalation,grant.escalation);
    // A config change retires the escalation rather than carrying it across
    // (the overage-clearing self-revert is proven in its own test below).
    assert!(owner.refresh_admission_with(2,0).unwrap().escalation.is_none());
}

#[test]
fn proven_stall_without_margin_headroom_wedges_loudly_instead_of_escalating() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("tight");let a=owner.allocate(&t,None).unwrap();
    fs::write(a.work.join("wip"),vec![0u8;64*1024]).unwrap();
    // An unreachable escalation margin: the floor never trips, the budget leg
    // holds, and the zero-repayment stall must surface as a WEDGE (the
    // generalized BR#14716 verdict) instead of a grant.
    let mut wedged=false;
    for _ in 0..(STALL_PASSES+4) {
        let status=owner.measure_with_limits_bounded(1,0,u64::MAX,0).unwrap();
        assert!(matches!(status.admission,Admission::Held {..}));
        assert!(status.escalation.is_none(),"no escalation without margin headroom");
        if status.wedge.is_some() { wedged=true; break; }
    }
    assert!(wedged,"the zero-repayment stall is a wedge verdict, not idle");
}

#[test]
fn the_stall_proof_is_repaid_only_by_admissible_bytes_falling() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("draining");let a=owner.allocate(&t,None).unwrap();
    fs::write(a.work.join("wip"),vec![0u8;640*1024]).unwrap();
    // Settle the byte state (the rise pass may start the clock — irrelevant
    // here), then prove: real repayment — a MATERIAL admissible fall (≥ the
    // threshold, or clearing the effective budget) — resets the proof clock:
    // a draining ladder is progress, never an absorbing deadlock. Growth and
    // reclassification do not reset it (not repayment — proven in the churn
    // test). (32 KiB steps over a 16 KiB material threshold: smaller deltas
    // vanish inside filesystem block granularity, and the noise-fall leg
    // below drives 8 KiB falls — reliably registered, reliably immaterial.)
    let material=16*1024u64;
    let measure=|owner:&Owner| owner.measure_with_limits_bounded(1,0,0,material).unwrap();
    let _settled=measure(&owner);
    let mut size=608*1024usize;
    for i in 0..(STALL_PASSES*2) {
        fs::write(a.work.join("wip"),vec![0u8;size]).unwrap();
        let status=measure(&owner);
        assert_eq!(status.stall_passes,0,"pass {i}: a material fall repays the hold and resets the stall");
        assert!(status.escalation.is_none());
        size=size.saturating_sub(32*1024);
    }
    // BR#23913 — the NOISE fall: 8 KiB steps under the 16 KiB threshold,
    // admissible still comfortably above the (base) effective budget — the
    // hold is NOT being repaid, so the proof must climb through it. This is
    // the Nov-30 du-refresh/trash-unlink reset storm pinned: noise must
    // never restart the 8-pass climb inside the states the relief exists
    // for. (Re-settle with a rise first: a rise is not repayment either.)
    fs::write(a.work.join("wip"),vec![0u8;120*1024]).unwrap();
    let _noise_settled=measure(&owner);
    let mut prev=measure(&owner).stall_passes;
    let mut noise_size=112*1024usize;
    for i in 0..3 {
        fs::write(a.work.join("wip"),vec![0u8;noise_size]).unwrap();
        let status=measure(&owner);
        assert!(status.admissible_bytes.unwrap()>1,"the noise-fall sequence keeps the hold in force");
        assert_eq!(status.stall_passes,prev+1,"pass {i}: a noise fall below the material threshold is not repayment — the proof climbs");
        assert!(status.escalation.is_none(),"no relief without the completed proof");
        prev=status.stall_passes;
        noise_size=noise_size.saturating_sub(8*1024);
    }
    // An overage under a floor hold is a real disk problem, not a budget
    // deadlock: the passes still count as zero repayment (the wedge verdict
    // applies to a full volume too), but no escalation can ever grant out
    // of it — the margin gate cannot be satisfied below the floor.
    let mut wedged=false;
    for _ in 0..(STALL_PASSES+4) {
        let status=owner.measure_with_limits_bounded(1,u64::MAX,0,0).unwrap();
        assert!(matches!(status.admission,Admission::Held {..}));
        assert!(status.escalation.is_none(),"no escalation can grant below the floor");
        if status.wedge.is_some() { wedged=true; break; }
    }
    assert!(wedged,"a full-volume zero-repayment stall is a wedge verdict");
}

#[test]
fn preserved_churn_never_resets_the_budget_stall_proof() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    // BR#6992 live shape, 2026-11-28 host: an open-task worktree (admissible)
    // beside a liveness-errored record (preserved). The healed hub let the
    // ladder keep resolving errored records — preserved bytes reclassified
    // into admissible (retained 532→523, +2.4 GiB) and resolved records left
    // the ledger (retained 523→518) — while the admissible total never fell
    // and dispatch stayed fenced. That churn is NOT repayment: reclaiming
    // preserved bytes can never open the budget gate, so it must not reset
    // the absorbing-deadlock proof.
    let t=ticket("open-task");let a=owner.allocate(&t,None).unwrap();
    fs::write(a.work.join("wip"),vec![0u8;64*1024]).unwrap();
    let e=ticket("liveness-errored");let b=owner.allocate(&e,None).unwrap();
    fs::write(b.work.join("wip"),vec![0u8;32*1024]).unwrap();
    let bid=b.id.clone();
    let errored=|owner:&Owner,error:Option<&str>| {
        let mut record=owner.read(&bid).unwrap();
        record.error=error.map(|message| message.into());
        owner.save(&record).unwrap();
    };
    errored(&owner,Some("task liveness unavailable; worktree retained"));
    let measure=|owner:&Owner| owner.measure_with_limits_bounded(1,0,0,0).unwrap();
    // Climb the proof clock under the frozen admissible total.
    let mut held=measure(&owner);
    while held.stall_passes<3 { held=measure(&owner); }
    let admissible_before=held.admissible_bytes.unwrap();
    // Churn event 1 — reclassification: the liveness verdict arrives, the
    // error clears, the record's bytes move preserved -> admissible.
    errored(&owner,None);
    let reclassified=measure(&owner);
    assert!(reclassified.admissible_bytes.unwrap()>admissible_before,"the reclassification raises the admissible total");
    assert_eq!(reclassified.stall_passes,held.stall_passes+1,"preserved->admissible churn is not repayment: the proof climbs through it");
    // Relabeling back to preserved LOWERS admissible: conservative reset —
    // the gate might genuinely be repaid by the relabel.
    errored(&owner,Some("task liveness unavailable; worktree retained"));
    let re_errored=measure(&owner);
    assert!(re_errored.admissible_bytes.unwrap()<reclassified.admissible_bytes.unwrap(),"relabeling to preserved lowers the admissible total");
    assert_eq!(re_errored.stall_passes,0,"a falling admissible total resets the proof");
    // Churn event 2 — removal: the record resolves and leaves the ledger,
    // its preserved bytes going with it — the 03:51Z live shape: pending,
    // retained, managed and preserved all move while admissible is
    // byte-identical.
    let mut pre=measure(&owner);
    while pre.stall_passes<2 { pre=measure(&owner); }
    fs::remove_file(owner.ledger.join(format!("{bid}.json"))).unwrap();
    let removed=measure(&owner);
    assert_eq!(removed.admissible_bytes,pre.admissible_bytes,"record removal leaves the admissible total untouched");
    assert_eq!(removed.stall_passes,pre.stall_passes+1,"record-removal churn is not repayment: the proof climbs");
    // The proof completes THROUGH the churn and escalates.
    let mut granted=None;
    for _ in 0..=(STALL_PASSES+2) {
        if let Some(escalation)=measure(&owner).escalation { granted=Some(escalation); break; }
    }
    let grant=granted.expect("the absorbing proof completes through preserved churn and escalates");
    assert_eq!(grant.to_bytes,removed.admissible_bytes.unwrap().saturating_add(ESCALATION_SLACK),"the grant is bounded to one slack above the stalled admissible total");
}

#[test]
fn the_escalation_self_reverts_when_the_overage_clears_below_the_configured_budget() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("relieved");let a=owner.allocate(&t,None).unwrap();
    fs::write(a.work.join("wip"),vec![0u8;64*1024]).unwrap();
    // A budget inside the overage: the shrunk state must land below it.
    let probe=owner.measure_with_limits_bounded(u64::MAX,0,0,0).unwrap();
    let budget=probe.admissible_bytes.unwrap().saturating_sub(32*1024);
    let measure=|owner:&Owner| owner.measure_with_limits_bounded(budget,0,0,0).unwrap();
    let mut grant=None;
    for i in 1..=STALL_PASSES {
        let status=measure(&owner);
        assert_eq!(status.stall_passes,i,"pass {i} climbs (the preceding Ready probe pass resets the clock)");
        if i==STALL_PASSES {
            grant=status.escalation.clone();
            assert!(grant.is_some(),"the proven stall escalates");
            assert!(matches!(status.admission,Admission::Ready),"the grant re-opens dispatch under the overage");
        }
    }
    assert!(grant.as_ref().is_some_and(|e| e.from_bytes==budget));
    // The overage clears below the configured budget: the escalation
    // self-reverts (distinct from the config-change retire path), the
    // proof clock resets, and the gate opens outright.
    fs::write(a.work.join("wip"),vec![0u8;1024]).unwrap();
    let reverted=measure(&owner);
    assert!(reverted.escalation.is_none(),"the escalation self-reverts once admissible drops below the configured budget");
    assert!(matches!(reverted.admission,Admission::Ready),"the cleared overage opens the gate outright");
    assert_eq!(reverted.stall_passes,0,"falling admissible resets the proof clock");
}

#[test]
fn an_absorbed_escalation_is_servo_maintained_while_the_budget_leg_holds() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("br23913-servo");let a=owner.allocate(&t,None).unwrap();
    fs::write(a.work.join("wip"),vec![0u8;64*1024]).unwrap();
    // BR#23913 — the Nov-30 recurrence, pinned: a relief was granted, then
    // ABSORBED (task-liveness reclassification moved preserved bytes into
    // admissible one-for-one — admissible rose past the granted to_bytes
    // while managed/available stayed flat) and a material fall had reset the
    // 8-pass proof mid-drain. The old law re-parked dispatch for hours
    // behind a relief it had already granted: no completed proof to re-grant,
    // no maintenance of the active one. The servo maintains it.
    let measure=|owner:&Owner| owner.measure_with_limits_bounded(1,0,0,0).unwrap();
    // Seed the post-grant-absorbed shape directly (the grant's 8 GiB slack
    // is the production scale — the seeded escalation is exactly the state
    // the full pass persists, so the splice is honest): an active, valid
    // escalation whose to_bytes has been absorbed (admissible ≥ to), with
    // the proof reset to zero by the material fall that preceded it.
    let mut seeded=measure(&owner);
    let absorbed_at=seeded.admissible_bytes.unwrap();
    seeded.escalation=Some(BudgetEscalation { from_bytes:1, to_bytes:absorbed_at, at:seeded.observed_at, passes:3, bumps:0 });
    seeded.stall_passes=0;
    owner.write_status(&seeded).unwrap();
    // The proof is INCOMPLETE (0 passes) and the relief is absorbed — the
    // exact state that parked the Nov-30 fleet. The servo bumps.
    let serviced=measure(&owner);
    let escalation=serviced.escalation.as_ref().expect("the servo maintains an absorbed relief");
    assert_eq!(escalation.to_bytes,absorbed_at.saturating_add(ESCALATION_SLACK),"the servo re-establishes a slack of headroom above the absorbed total");
    assert_eq!(escalation.bumps,1,"the maintenance bump is counted");
    assert_eq!(escalation.passes,3,"the entry proof is preserved across servo bumps");
    assert_eq!(escalation.from_bytes,1);
    assert!(matches!(serviced.admission,Admission::Ready),"the maintained relief re-opens dispatch");
    assert_eq!(serviced.stall_passes,1,"the proof clock keeps climbing independently of the servo");
    // The sampler honours (never grants) the servo-maintained escalation.
    let sampled=owner.refresh_admission_with(1,0).unwrap();
    assert_eq!(sampled.escalation,serviced.escalation,"the sampler honours the maintained relief");
    // No escalation, incomplete proof: the servo never GRANTS — the 8-pass
    // proof stays the only entry condition (fail-closed preserved).
    let mut ungranted=sampled;
    ungranted.escalation=None;
    ungranted.stall_passes=0;
    owner.write_status(&ungranted).unwrap();
    let refused=measure(&owner);
    assert!(refused.escalation.is_none(),"no relief without the completed absorbing proof");
    assert!(matches!(refused.admission,Admission::Held {..}));
    // The safety legs gate the servo exactly as they gate the entry grant:
    // an absorbed relief under an unreachable margin is CARRIED unchanged
    // (never dropped — the relief is still valid — but never advanced into
    // a volume without headroom for the growth it admits).
    let mut tight=refused;
    tight.escalation=Some(BudgetEscalation { from_bytes:1, to_bytes:absorbed_at, at:tight.observed_at, passes:3, bumps:0 });
    tight.stall_passes=0;
    owner.write_status(&tight).unwrap();
    let held=owner.measure_with_limits_bounded(1,0,u64::MAX,0).unwrap();
    let carried=held.escalation.as_ref().expect("the valid relief is carried under a tight margin");
    assert_eq!((carried.to_bytes,carried.bumps),(absorbed_at,0),"no servo bump without margin headroom");
    assert!(matches!(held.admission,Admission::Held {..}),"the absorbed budget leg holds without headroom to advance");
}

#[test]
fn escalation_margin_legality_brackets_the_floor_edge() {
    // BR#23913 — the near-floor legality edge. The Nov-30 razor: floor 5 GiB
    // + margin 32 GiB demanded 37 GiB free against 37.63 GiB — the bump was
    // one log-write from permanently illegal while the deadlock persisted.
    // The margin is re-derived (floor + 2×slack ≈ 21 GiB total by default);
    // the LAW is `available >= floor + margin`. Bracket the live edge with
    // a per-pass re-derived edge with a 1 GiB tolerance. The margin cannot
    // be pinned once before the loop: every pass itself refills the journal
    // reserves (BR#22634) AFTER the escalation decision, and the suite's
    // concurrent sandboxes move the shared volume — a pre-pinned margin
    // drifts outside the law mid-proof and the "inside" case silently
    // becomes the refusal case (observed: 10 passes, Held, never granted).
    // Re-deriving from the live free bytes each pass keeps each call's own
    // decision on the intended side, and 1 GiB absorbs the intra-call drift
    // while staying far off any rival law (a 2×margin law is 16+ GiB away).
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("razor-inside");let a=owner.allocate(&t,None).unwrap();
    fs::write(a.work.join("wip"),vec![0u8;64*1024]).unwrap();
    let tolerance:u64=1024*1024*1024;
    // INSIDE the line (margin one tolerance under the live free bytes):
    // the proven stall escalates.
    let mut granted=None;
    for _ in 0..(STALL_PASSES+2) {
        let avail=available_bytes(&owner.allocations).unwrap();
        let margin=avail.saturating_sub(tolerance);
        let status=owner.measure_with_limits_bounded(1,0,margin,0).unwrap();
        if status.escalation.is_some() { granted=Some(status); break; }
        assert!(matches!(status.admission,Admission::Held {..}));
    }
    assert!(granted.is_some(),"a stall with headroom inside the margin escalates");
    // OUTSIDE the line (margin one tolerance over the live free bytes), on
    // a fresh sandbox: the same stall NEVER escalates — it wedges loudly.
    let sandbox2=Sandbox::new();let owner2=sandbox2.owner();ready(&owner2);
    let t2=ticket("razor-outside");let a2=owner2.allocate(&t2,None).unwrap();
    fs::write(a2.work.join("wip"),vec![0u8;64*1024]).unwrap();
    let mut wedged=false;
    for _ in 0..(STALL_PASSES+4) {
        let avail=available_bytes(&owner2.allocations).unwrap();
        let margin2=avail.saturating_add(tolerance);
        let status=owner2.measure_with_limits_bounded(1,0,margin2,0).unwrap();
        assert!(status.escalation.is_none(),"no escalation one tolerance outside the margin line");
        if status.wedge.is_some() { wedged=true; break; }
    }
    assert!(wedged,"the outside-the-line stall is a wedge verdict, not a silent park");
}

#[test]
fn budget_hold_reason_fences_only_a_fresh_budget_leg_hold() {
    let sandbox=Sandbox::new();
    let cfg: DispatchConfig = serde_json::from_value(json!({"url":"http://127.0.0.1:1","label":"workspace-budget-fence","workdir":sandbox.0.join("disk")})).unwrap();
    let ledger=gateway_pipeline::root(&cfg).unwrap().join("workspaces");
    fs::create_dir_all(&ledger).unwrap();
    let write_status=|admission:serde_json::Value,admissible:u64,available:u64,age_ms:u64|{
        journal::write_file(&ledger.join("status.json"),&serde_json::to_vec(&json!({
            "observed_at":now_ms().saturating_sub(age_ms),"last_reconciled_at":now_ms(),"managed_bytes":admissible,"cache_bytes":0,"evidence_bytes":0,"reclaimed_bytes":0,
            "resources":1,"pending":1,"retained":0,"budget_bytes":0,"available_bytes":available,"admission":admission,
            "admissible_bytes":admissible,"preserved_bytes":0})).unwrap()).unwrap();
    };
    let held=json!({"kind":"held","reason":"workspace disk budget: reclamation continues"});
    // Fresh budget-leg hold: named and loud.
    write_status(held.clone(),150*1024*1024*1024,100*1024*1024*1024,0);
    let reason=Owner::budget_hold_reason(&cfg).expect("a fresh budget hold advertises");
    assert!(reason.contains("workspace disk budget"),"{reason}");
    // The advertised inventory carries the fence: masked availability + resource_hold.
    let fenced=super::super::inventory_with_runtime(&cfg,json!({"backend":"test","availability":{"kind":"usable","model":"m"},"alternatives":[]}),None);
    assert_eq!(fenced["availability"]["kind"],"unavailable","the budget hold masks the advertised availability");
    assert!(fenced["resource_hold"]["reason"].as_str().unwrap().contains("workspace disk budget"),"the hub sees a named resource_held host");
    // Stale proof: fail open — local admission remains the authoritative gate.
    write_status(held.clone(),150*1024*1024*1024,100*1024*1024*1024,121_000);
    assert!(Owner::budget_hold_reason(&cfg).is_none(),"a stale proof is not advertised");
    // Ready admission: nothing to fence.
    write_status(json!({"kind":"ready"}),10,100*1024*1024*1024,0);
    assert!(Owner::budget_hold_reason(&cfg).is_none());
    // The floor leg owns its own first-hand fence, not this one.
    write_status(held,10,0,0);
    assert!(Owner::budget_hold_reason(&cfg).is_none(),"a floor hold is the floor leg's advertisement");
    let _=fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
}

// BR#24029 — the ENOSPC wedge: the reconcile pass must survive a full
// volume long enough to free bytes, the reserve must come back the moment
// any leg frees reserve-room, and a completed removal must never wedge on
// its own accounting receipt.

#[test]
fn lock_creation_on_a_full_volume_draws_the_journal_reserve() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();
    // The reserve sits beside the ledger: the draw walks up from the lock
    // path and finds it on the first level (exactly the shape of a real
    // ledger under its owner root).
    super::super::attempt_journal::ensure_reserve_sized(&owner.ledger,64*1024);
    let id="br24029-lock-draw";
    super::super::worker_session::arm_open_fault(owner.ledger.join(format!("{id}.lock")));
    let guard=owner.lock(id).unwrap().expect("the storage-full open drew the reserve and retried");
    drop(guard);
    assert_eq!(fs::metadata(owner.ledger.join(".journal-reserve.bin")).unwrap().len(),0,"the draw emptied the reserve");
    // With the reserve REMOVED (a drained 0-byte file is still drawable —
    // the draw never makes a write worse than a plain ENOSPC) the same open
    // fails exactly as before.
    fs::remove_file(owner.ledger.join(".journal-reserve.bin")).unwrap();
    let other="br24029-lock-dry";
    super::super::worker_session::arm_open_fault(owner.ledger.join(format!("{other}.lock")));
    assert!(owner.lock(other).is_err(),"an empty reserve is not a licence to invent blocks");
    super::super::worker_session::disarm_open_fault(&owner.ledger.join(format!("{other}.lock")));
}

#[test]
fn a_storage_full_record_lock_skips_the_record_not_the_pass() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    for id in ["br24029-locked-out","br24029-proceeds"] {
        owner.save(&Resource{version:1,id:id.into(),location:Location::Managed{root:owner.allocations.join(id)},
            phase:Phase::InUse{owner:attempt(&ticket(id))},observed_bytes:0,checked_at:0,retry_at:0,error:None,
            last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,class:None,quota_bytes:None,disposal_deadline:None}).unwrap();
    }
    super::super::worker_session::arm_open_fault(owner.ledger.join("br24029-locked-out.lock"));
    owner.reconcile(&[]).unwrap();
    super::super::worker_session::disarm_open_fault(&owner.ledger.join("br24029-locked-out.lock"));
    assert_eq!(owner.read("br24029-locked-out").unwrap().checked_at,0,"the record that could not be locked was skipped");
    assert!(owner.read("br24029-proceeds").unwrap().checked_at>0,"its sibling was still visited — the pass survived");
}

fn deleting_fixture(sandbox:&Sandbox,owner:&Owner,id:&str,create_trash:bool) -> (String,PathBuf,u64) {
    let t=ticket(id);let a=owner.allocate(&t,None).unwrap();
    let real_id=a.id.clone();let root=a.root.clone();drop(a);
    let trash=root.parent().unwrap().join(format!(".bridge-reclaim-{real_id}"));
    fs::write(root.join("tmp/large"),vec![1u8;512*1024]).unwrap();
    let bytes=disk_bytes(&root).unwrap();
    if create_trash { fs::rename(&root,&trash).unwrap(); } else { fs::remove_dir_all(&root).unwrap(); }
    let mut record=owner.read(&real_id).unwrap();
    record.phase=Phase::Deleting{operation_id:real_id.clone(),bytes_before:bytes,repositories:vec![],trash:trash.clone()};
    record.checked_at=0;record.retry_at=0;record.error=None;owner.save(&record).unwrap();
    (real_id,trash,bytes)
}

#[test]
fn delete_first_completion_survives_a_full_volume_receipt_write() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let (id,trash,bytes)=deleting_fixture(&sandbox,&owner,"br24029-delete-first",true);
    // The receipt write is the wedge: armed storage-full, no reserve anywhere.
    super::super::attempt_journal::arm_write_fault(owner.ledger.join("removals").join(format!("{id}.json")));
    owner.reconcile(&[]).unwrap();
    super::super::attempt_journal::disarm_write_fault(&owner.ledger.join("removals").join(format!("{id}.json")));
    assert!(!trash.exists(),"the physical removal completed");
    assert!(!owner.ledger.join("removals").join(format!("{id}.json")).exists(),"a wedged receipt stays unwritten — never torn");
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed{..}),"the completed removal is not error-looped on its own accounting");
    assert_eq!(record.observed_bytes,0);
    let _=bytes;
}

#[test]
fn a_vanished_trash_completes_the_removal_without_refencing() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let (id,trash,_)=deleting_fixture(&sandbox,&owner,"br24029-vanished",false);
    super::super::attempt_journal::arm_write_fault(owner.ledger.join("removals").join(format!("{id}.json")));
    owner.reconcile(&[]).unwrap();
    super::super::attempt_journal::disarm_write_fault(&owner.ledger.join("removals").join(format!("{id}.json")));
    assert!(!trash.exists());
    assert!(matches!(owner.read(&id).unwrap().phase,Phase::Removed{..}),"nothing is left to fence: the mid-removal record completes (the generalized 28d8b0505 mechanism)");
}

#[test]
fn measure_refills_the_reserve_whenever_the_fill_can_succeed() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let workdir_reserve=PathBuf::from(&owner.cfg.workdir).join(".journal-reserve.bin");
    assert!(workdir_reserve.exists(),"ready() filled the workdir reserve");
    { let f=fs::OpenOptions::new().write(true).open(&workdir_reserve).unwrap(); f.set_len(0).unwrap(); }
    // A floor the volume can never satisfy pins the OLD gate closed
    // (available > floor + reserve is false) — the relaxed gate refills
    // anyway, because a fill below the reserve size cannot wedge anything.
    let floor=u64::MAX/2;
    owner.measure_with_limits(1,floor).unwrap();
    assert!(fs::metadata(&workdir_reserve).unwrap().len()>=super::super::attempt_journal::reserve_bytes(),"the drawn reserve came back while the volume is still held");
}

#[test]
fn the_mid_pass_refill_restores_a_drawn_reserve() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let workdir_reserve=PathBuf::from(&owner.cfg.workdir).join(".journal-reserve.bin");
    { let f=fs::OpenOptions::new().write(true).open(&workdir_reserve).unwrap(); f.set_len(0).unwrap(); }
    owner.refill_reserve();
    assert!(fs::metadata(&workdir_reserve).unwrap().len()>=super::super::attempt_journal::reserve_bytes(),"freed bytes return the reserve within the same pass");
}

// BR#25342 — the fire-9 wedge (2026-12-04): at exactly 0 bytes free the
// journal reserve is the ladder's ONLY write budget, and the proof writers
// (status.json proofs, progress stamps, the status lock) used to DRAW it
// dry on every failing write — refill happens only once bytes are free, so
// the ladder, whose journal authorizes the deletions that would refill the
// volume, was left with nothing while stale workspaces sat reclaimable for
// 49 minutes. The reserve belongs to the ladder; the proofs degrade to
// their normal best-effort failure. And the two journal saves inside the
// removal machine may never gate the byte-freeing deletion itself.

#[test]
fn proof_writers_never_draw_the_ladder_reserve() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    super::super::attempt_journal::ensure_reserve_sized(&owner.ledger,64*1024);
    let reserve_len=|| fs::metadata(owner.ledger.join(".journal-reserve.bin")).unwrap().len();
    // The stamp is the sampler-facing writer: armed storage-full, the OLD
    // path drew the 64 KiB reserve to 0 on the first failed write — the
    // sampler re-proofs often enough to drain it between passes.
    super::super::attempt_journal::arm_write_fault(owner.ledger.join("status.json"));
    let progress=PassProgress{started_at:now_ms(),batch:4,visited:0,skipped_faults:0,updated_at:now_ms(),running:true,deleted:0,reclaimed_bytes:0,duration_ms:0};
    owner.stamp_progress(&progress);
    super::super::attempt_journal::disarm_write_fault(&owner.ledger.join("status.json"));
    assert!(reserve_len()>=64*1024,"the stamp left the ladder's reserve intact");
    // Same law for the serialized proof writer (the sampler's own path).
    super::super::attempt_journal::arm_write_fault(owner.ledger.join("status.json"));
    let status=owner.status().unwrap();
    assert!(owner.write_status(&status).is_err(),"the armed proof write still fails — no invented blocks");
    super::super::attempt_journal::disarm_write_fault(&owner.ledger.join("status.json"));
    assert!(reserve_len()>=64*1024,"the proof write left the ladder's reserve intact");
}

fn removing_fixture(_sandbox:&Sandbox,owner:&Owner,id:&str) -> (String,PathBuf,u64) {
    let t=ticket(id);let a=owner.allocate(&t,None).unwrap();
    let real_id=a.id.clone();let root=a.root.clone();drop(a);
    let trash=root.parent().unwrap().join(format!(".bridge-reclaim-{real_id}"));
    fs::write(root.join("tmp/large"),vec![1u8;512*1024]).unwrap();
    let bytes=disk_bytes(&root).unwrap();
    fs::rename(&root,&trash).unwrap();
    let mut record=owner.read(&real_id).unwrap();
    record.phase=Phase::Removing{operation_id:real_id.clone(),bytes_before:bytes,repositories:vec![],snapshots:vec![],trash:trash.clone()};
    record.checked_at=0;record.retry_at=0;record.error=None;owner.save(&record).unwrap();
    (real_id,trash,bytes)
}

#[test]
fn a_removing_record_completes_its_deletion_through_a_full_volume_save() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let (id,trash,_)=removing_fixture(&sandbox,&owner,"br25342-removing");
    // The Removing→Deleting transition save is the wedge: armed storage-full
    // with no reserve anywhere, the old `?` re-entered the Removing arm
    // every 30s (trash exists → skip rename → save fails) while the tree's
    // bytes sat journalled in trash forever.
    super::super::attempt_journal::arm_write_fault(owner.ledger.join(format!("{id}.json")));
    owner.reconcile(&[]).unwrap();
    super::super::attempt_journal::disarm_write_fault(&owner.ledger.join(format!("{id}.json")));
    assert!(!trash.exists(),"the byte-freeing deletion ran past the failed save");
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed{..}),"the removal completed and banked");
    assert_eq!(record.observed_bytes,0);
}

#[test]
fn an_emergency_reclaimable_deletes_first_and_journals_retroactively() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);let t=ticket("br25342-emergency");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    // The value fences stand down for the vanished snapshot (the br23913
    // stand-down), the tree's bytes live in the allocation root, and the
    // authorization save cannot land: armed storage-full, no reserve
    // anywhere. The fences are reads — rename+unlink need no blocks — so
    // the removal proceeds and the journal lands retroactively on the
    // freed blocks.
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Reclaimable {snapshots:vec![Snapshot {path:work.clone()}]};
    record.last_activity_at=1;
    owner.save(&record).unwrap();
    fs::remove_dir_all(&work).unwrap();
    super::super::attempt_journal::arm_write_fault(owner.ledger.join(format!("{id}.json")));
    owner.reconcile(&[]).unwrap();
    super::super::attempt_journal::disarm_write_fault(&owner.ledger.join(format!("{id}.json")));
    assert!(!root.exists(),"the emergency path renamed the allocation root away");
    assert!(!root.parent().unwrap().join(format!(".bridge-reclaim-{id}")).exists(),"the trash was deleted in the same pass, not stranded");
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed{..}),"the completion save rode the freed blocks");
    assert!(record.error.is_none(),"no error-loop churn: {:?}",record.error);
}

#[test]
fn a_crash_between_rename_and_removal_never_strands_trash_bytes() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("br25342-crash");let a=owner.allocate(&t,None).unwrap();
    let id=a.id.clone();let root=a.root.clone();drop(a);
    let trash=root.parent().unwrap().join(format!(".bridge-reclaim-{id}"));
    fs::write(root.join("tmp/large"),vec![1u8;512*1024]).unwrap();
    fs::rename(&root,&trash).unwrap();
    // The record never journaled the transition (crash between the trash
    // rename and the Removing save): it still reads Reclaimable while the
    // root is gone and the trash holds the bytes. The vanished-root arm
    // must sweep the record's OWN trash — the name embeds this record's
    // id — or the bytes strand forever beside a Removed{0} record.
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Reclaimable{snapshots:vec![]};
    record.checked_at=0;record.retry_at=0;record.error=None;owner.save(&record).unwrap();
    owner.reconcile(&[]).unwrap();
    assert!(!trash.exists(),"the vanished-root arm swept the record's own trash");
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed{..}));
    if let Phase::Removed{reclaimed_bytes,..}=&record.phase { assert!(*reclaimed_bytes>0,"the swept trash is banked, not vanished"); }
}

#[test]
fn the_fence_tail_reports_the_wedge_not_a_motto() {
    let sandbox=Sandbox::new();let cfg=sandbox.cfg();
    // No status proof at all: fail-open keeps the old motto.
    assert_eq!(Owner::reclamation_note(&cfg),"workspace reclamation continues");
    let owner=sandbox.owner();ready(&owner);
    // reclamation_note reads the PROOF at the lifecycle root's workspaces
    // ledger — the same file local admission's budget_hold_reason reads —
    // not the sandbox journal dir (Sandbox::owner wires its own ledger).
    let proof_root=super::super::gateway_pipeline::root(&cfg).unwrap().join("workspaces");
    let ledger_status=proof_root.join("status.json");
    // Seed the fresh proof of a completed pass (ready() measured it).
    journal::write_file(&ledger_status,&serde_json::to_vec(&owner.status().unwrap()).unwrap()).unwrap();
    // Fresh completed pass: the motto carries its evidence, not a slogan.
    let fresh=Owner::reclamation_note(&cfg);
    assert!(fresh.contains("reclamation continues"),"got: {fresh}");
    assert!(fresh.contains("last completed pass"),"got: {fresh}");
    // A stale completed pass (the Dec-1 signature: the sampler keeps
    // observed_at fresh while passes fail) reads STALLED.
    let mut stalled=owner.status().unwrap();
    stalled.last_reconciled_at=now_ms().saturating_sub(400_000);
    journal::write_file(&ledger_status,&serde_json::to_vec(&stalled).unwrap()).unwrap();
    let note=Owner::reclamation_note(&cfg);
    assert!(note.contains("reclamation STALLED"),"got: {note}");
    // The BR#14716 wedge verdict must never read as "continues" — the
    // fire-9 hub relayed the motto while reclamation was provably dead.
    // BR#25342 — the verdict must also survive the roundtrip: Option<()>
    // serialized to the same JSON null as None, so persisted proofs always
    // read wedge-absent (this assert failed on the old type by construction).
    let mut wedged=owner.status().unwrap();
    wedged.wedge=Some(true);
    journal::write_file(&ledger_status,&serde_json::to_vec(&wedged).unwrap()).unwrap();
    let note=Owner::reclamation_note(&cfg);
    assert!(note.contains("reclamation WEDGED"),"got: {note}");
    assert!(!note.contains("continues"),"the wedged tail must not keep the motto: {note}");
}

// BR#24197 — the Dec-1 "dead again" root fix. One unreadable record file
// used to abort `records()`, which killed BOTH status writers on the same
// tick (the reconcile pass AND the admission sampler), so the proof aged
// out, admission flipped Held and dispatch fenced while every other record
// was visitable. The pass is now per-record fault-tolerant, the crawl is
// visible while it runs, and the floor leg has the same zero-progress
// stall proof the budget leg got in BR#6992.

fn br24197_legacy_record(owner:&Owner,n:u64) -> String {
    let root=PathBuf::from(&owner.cfg.workdir).join(format!("br24197-ok-{n}"));fs::create_dir_all(&root).unwrap();
    let id=legacy::allocation_id("legacy",&root).unwrap();
    owner.save(&Resource {version:1,id:id.clone(),location:Location::Legacy {root:root.clone(),task:Some("BR#123".into())},phase:Phase::LegacyUnproved,observed_bytes:0,checked_at:0,retry_at:0,error:None,last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,class:None,quota_bytes:None,disposal_deadline:None}).unwrap();
    id
}

#[test]
fn one_unreadable_record_is_a_pass_fault_not_a_pass_abort() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let ok0=br24197_legacy_record(&owner,0);let _ok1=br24197_legacy_record(&owner,1);
    let corrupt_id="br24197-corrupt";
    fs::write(owner.ledger.join(format!("{corrupt_id}.json")),b"{ this is not a workspace record").unwrap();
    // The strict listing really does abort (the pre-fix law, kept for
    // callers that need every record) — the PASS must not.
    assert!(owner.records().is_err());
    let status=owner.reconcile(&[]).unwrap();
    assert_eq!(status.resources,3,"the corrupt record stays in the census as errored");
    assert!(status.error_head.iter().any(|(id,_)| id==corrupt_id),"the fault is named on the status first-hand");
    let progress=status.pass_progress.expect("the closed crawl stamp summarises the pass");
    assert!(!progress.running);
    assert_eq!(progress.visited,2,"both healthy records were visited despite the corrupt sibling");
    assert_eq!(progress.skipped_faults,1);
    assert!(owner.read(&ok0).unwrap().checked_at>0,"the healthy record was reconciled");
}

#[test]
fn the_admission_sampler_survives_a_corrupt_record() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    fs::write(owner.ledger.join("sampler-corrupt.json"),b"not a record").unwrap();
    // Pre-fix, the sampler aborted here — the second status writer dying on
    // the same corrupt file is what aged the proof out and fenced dispatch.
    let status=owner.refresh_admission().unwrap();
    assert_eq!(status.resources,1,"the corrupt record stays in the census");
    assert_eq!(status.retained,1);
    assert!(status.error_head.iter().any(|(id,_)| id=="sampler-corrupt"));
}

#[test]
fn the_floor_leg_counts_zero_progress_passes_and_wedges() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();
    // Budget leg stays OPEN (u64::MAX budget) so this proof isolates the
    // floor leg; an unreachable floor holds admission forever with no
    // free-space rise.
    let floor=u64::MAX/2;
    // Hermetic: the law is keyed on real statvfs and ANY rise resets the
    // proof, so ambient page-level wobble on a busy volume resets it
    // mid-proof (observed 9/10 on a shared host). Pin the reading and
    // assert the rise-reset law explicitly below instead.
    super::pin_available_bytes(Some(10_000_000));
    let measure=|owner:&Owner| owner.measure_with_limits_bounded(u64::MAX,floor,0,u64::MAX).unwrap();
    let mut status=measure(&owner);
    assert!(matches!(status.admission,Admission::Held{..}),"the floor leg holds");
    assert_eq!(status.floor_stall_passes,0,"the proof STARTS at the first held pass");
    assert!(status.wedge.is_none());
    for pass in 1..=STALL_PASSES { status=measure(&owner); assert_eq!(status.floor_stall_passes,pass,"zero-progress floor-held passes accumulate"); }
    assert!(status.wedge.is_some(),"STALL_PASSES floor-held zero-progress passes wedge");
    assert!(matches!(&status.admission,Admission::Held{reason} if reason.contains("FLOOR LEG")),"the hold reason names the floor leg first-hand");
    assert!(status.pass_progress.is_none(),"direct measure calls carry no crawl stamp");
    // A real free-space rise is reclaim/external progress: it resets the
    // proof (and clears the wedge verdict) even while the floor leg still
    // holds.
    super::pin_available_bytes(Some(20_000_000));
    status=measure(&owner);
    assert_eq!(status.floor_stall_passes,0,"a free-space rise resets the proof");
    assert!(status.wedge.is_none(),"progress clears the wedge verdict");
    super::pin_available_bytes(None);
}

// BR#24197 remainder — the legs PR #500 did not carry: the path-escaped
// record class with first-hand fault naming, the marathon-du census
// demotion, and the closed pass summary's own deletion accounting.

#[test]
fn an_escaped_managed_record_is_a_named_pass_fault_not_an_abort() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let ok0=br24197_legacy_record(&owner,0);
    let escaped_id="br24197-escaped";
    let foreign=sandbox.0.join("elsewhere").join(escaped_id);
    fs::create_dir_all(&foreign).unwrap();
    owner.save(&Resource{version:1,id:escaped_id.into(),location:Location::Managed{root:foreign},phase:Phase::LegacyUnproved,
        observed_bytes:0,checked_at:0,retry_at:0,error:None,last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,class:None,quota_bytes:None,disposal_deadline:None}).unwrap();
    // The strict listing really does abort (the pre-fix law, kept for
    // callers that need every record) — the PASS must not.
    let strict=owner.records().err().expect("the strict listing aborts on the escaped record");
    assert!(strict.contains(escaped_id),"the strict abort names the record: {strict}");
    let status=owner.reconcile(&[]).unwrap();
    assert_eq!(status.resources,2,"the escaped record stays in the census as errored");
    let (_,error)=status.error_head.iter().find(|(id,_)|id==escaped_id).expect("the escaped record is named on the status first-hand");
    assert!(error.contains("expected root"),"the fault names the expected root: {error}");
    assert!(error.contains("found root"),"the fault names the actual root: {error}");
    let progress=status.pass_progress.expect("the closed crawl stamp summarises the pass");
    assert!(!progress.running);
    assert_eq!(progress.visited,1,"the healthy record was visited despite the escaped sibling");
    assert_eq!(progress.skipped_faults,1);
    assert!(owner.read(&ok0).unwrap().checked_at>0,"the healthy record was reconciled");
}

#[cfg(unix)]
#[test]
fn a_marathon_du_failure_demotes_the_record_not_the_census() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    // A Managed record whose root cannot be read (mode 000): the census du
    // fails on exactly this record. Pre-remainder, disk_bytes' `?` aborted
    // the whole measure — one unreadable record froze status.json and aged
    // the admission proof out (the marathon-du class). It is now a named
    // census fault: errored, retried by the next census, never an abort.
    let id="br24197-du";
    let root=owner.allocations.join(id);
    fs::create_dir_all(&root).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&root,fs::Permissions::from_mode(0o000)).unwrap();
    owner.save(&Resource{version:1,id:id.into(),location:Location::Managed{root:root.clone()},phase:Phase::LegacyUnproved,
        observed_bytes:0,checked_at:0,retry_at:0,error:None,last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,class:None,quota_bytes:None,disposal_deadline:None}).unwrap();
    let status=owner.measure().unwrap();
    assert_eq!(status.resources,1,"the du-failed record is counted once (listed, errored — not double-counted as a fault row)");
    assert_eq!(status.retained,1,"a record whose bytes cannot be measured counts as errored");
    let (_,error)=status.error_head.iter().find(|(rid,_)|rid==id).expect("the du fault is named on the status first-hand");
    assert!(error.contains("du demoted"),"the fault says what demoted it: {error}");
    let _=fs::set_permissions(&root,fs::Permissions::from_mode(0o700));
}

#[test]
fn the_pass_end_summary_carries_its_own_deletions_and_reclaim() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("br24197-end");let a=owner.allocate(&t,None).unwrap();let id=a.id.clone();let root=a.root.clone();drop(a);
    let trash=root.parent().unwrap().join(format!(".bridge-reclaim-{id}"));
    fs::write(root.join("tmp/large"),vec![1u8;512*1024]).unwrap();let bytes=disk_bytes(&root).unwrap();fs::rename(&root,&trash).unwrap();
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Deleting {operation_id:"fixture-br24197-end-removal".into(),bytes_before:bytes,repositories:vec![],trash:trash.clone()};
    owner.save(&record).unwrap();
    let status=owner.reconcile(&[]).unwrap();
    let progress=status.pass_progress.expect("the closed crawl stamp summarises the pass");
    assert!(!progress.running);
    assert_eq!(progress.visited,1);
    assert!(progress.deleted>=1,"the pass summary counts its completed removals");
    assert!(progress.reclaimed_bytes>=512*1024,"the pass summary banks the bytes this pass reclaimed: {}",progress.reclaimed_bytes);
    assert!(status.reclaimed_bytes>=512*1024,"the cumulative census agrees");
}

// BR#24613 — storage ledger v2 (ADR BR#24611 §5.1/§5.4): per-session storage
// classes, per-class quotas, per-record disposal deadlines, the TOTAL
// phase→obligation map, additive status v2, and quota fencing at allocation.

fn ledger_v2_record(id:&str,root:std::path::PathBuf,phase:Phase) -> Resource {
    Resource{version:1,id:id.into(),location:Location::Managed{root},phase,observed_bytes:0,checked_at:0,retry_at:0,error:None,
        last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,
        class:None,quota_bytes:None,disposal_deadline:None}
}

#[test]
fn ledger_v2_stamps_class_quota_and_disposal_deadline_at_write_ahead_allocation_br24613() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("br24613-stamp");let before=now_ms();
    let a=owner.allocate(&t,None).unwrap();
    let record=owner.read(&a.id).unwrap();
    assert_eq!(record.class,Some(Class::SourceWip),"managed work payload is source_wip — the BR#14525 durability boundary");
    assert_eq!(record.quota_bytes,Some(Class::SourceWip.quota_bytes()),"the per-class quota is stamped beside the class");
    let ttl=worktree_ttl().as_millis() as u64;
    let deadline=record.disposal_deadline.expect("the per-record disposal deadline (BR#14525 TTL made per-record) is stamped write-ahead");
    assert!(deadline>=before.saturating_add(ttl),"deadline anchors at the write-ahead stamp, not the first visit");
    assert!(deadline<=now_ms().saturating_add(ttl),"deadline is now+TTL");
    // The refcounted repository pool is base-class: pool-owned, no per-session deadline.
    let mut pool=ledger_v2_record("pool-fixture",sandbox.0.join("pool"),Phase::Cached{last_used_at:before});
    pool.location=Location::RepositoryCache{root:sandbox.0.join("pool"),authority:CacheAuthority::ExclusiveAllocation};
    pool.class=Some(Class::Base);pool.quota_bytes=Some(Class::Base.quota_bytes());
    owner.save(&pool).unwrap();
    let cached=owner.read("pool-fixture").unwrap();
    assert_eq!(cached.class,Some(Class::Base));assert_eq!(cached.disposal_deadline,None,"pool bytes live on LRU eviction, not a session deadline");
    // The phase→obligation map is TOTAL: every phase of the closed machine
    // answers with an explicit retention {reason, deadline} or a disposal
    // debt — the match itself has no wildcard arm, so a phase added without
    // declaring its obligation cannot build (compile-time exhaustiveness).
    let phases: Vec<(&str,Phase)> = vec![
        ("Cached",Phase::Cached{last_used_at:before}),
        ("InUse",Phase::InUse{owner:attempt(&t)}),
        ("LegacyUnproved",Phase::LegacyUnproved),
        ("Released",Phase::Released{owner:attempt(&t)}),
        ("Preserving",Phase::Preserving{owner:attempt(&t),snapshots:vec![]}),
        ("Reclaimable",Phase::Reclaimable{snapshots:vec![]}),
        ("Removing",Phase::Removing{operation_id:"op-br24613".into(),bytes_before:0,repositories:vec![],snapshots:vec![],trash:sandbox.0.join("trash")}),
        ("Deleting",Phase::Deleting{operation_id:"op-br24613".into(),bytes_before:0,repositories:vec![],trash:sandbox.0.join("trash")}),
        ("Removed",Phase::Removed{reclaimed_bytes:0,at:before}),
    ];
    let mut answered=0;
    for (name,phase) in phases {
        let record=ledger_v2_record("phase-fixture",sandbox.0.join("phase"),phase);
        match Owner::obligation(&record) {
            Obligation::Retain{reason,deadline} => {assert!(!reason.is_empty(),"{name}: retention names WHY it holds");assert!(deadline>0,"{name}: retention names UNTIL when");}
            Obligation::Dispose{deadline} => assert!(deadline>0,"{name}: disposal names BY when"),
        }
        answered+=1;
    }
    assert_eq!(answered,9,"no phase of the closed machine is without an obligation");
}

#[test]
fn ledger_v2_migration_infers_class_and_a_past_deadline_becomes_a_counted_obligation_br24613() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    // Pre-ledger records (class/quota/deadline None — the live pile's shape).
    let work_root=sandbox.0.join("scratch").join("work");fs::create_dir_all(&work_root).unwrap();
    let mut wip=ledger_v2_record("legacy-wip",work_root.clone(),Phase::LegacyUnproved);
    wip.location=Location::Legacy{root:work_root.clone(),task:Some("BR#1".into())};
    wip.observed_bytes=4096;
    owner.save(&wip).unwrap();
    owner.reconcile(&[]).unwrap();
    let migrated=owner.read("legacy-wip").unwrap();
    assert_eq!(migrated.class,Some(Class::SourceWip),"Managed/Legacy work+checkout payload infers source_wip");
    assert!(migrated.quota_bytes.is_some() && migrated.disposal_deadline.is_some(),"the sweep stamps quota+deadline in place");
    // cache-shaped and evidence-shaped paths infer their class from Location/paths.
    // (Fresh LIVE records — a Removed clone would file straight to the archive.)
    let cache_root=sandbox.0.join("scratch").join("cache").join("cargo");fs::create_dir_all(&cache_root).unwrap();
    let mut cache_shaped=ledger_v2_record("cache-shaped",cache_root.clone(),Phase::LegacyUnproved);
    cache_shaped.location=Location::Legacy{root:cache_root,task:None};
    owner.save(&cache_shaped).unwrap();
    let logs_dir=sandbox.0.join("scratch").join("logs");fs::create_dir_all(&logs_dir).unwrap();
    fs::write(logs_dir.join("output.jsonl"),b"bounded live output").unwrap();
    let mut evidence_shaped=ledger_v2_record("evidence-shaped",logs_dir.join("output.jsonl"),Phase::LegacyUnproved);
    evidence_shaped.location=Location::Legacy{root:logs_dir.join("output.jsonl"),task:None};
    owner.save(&evidence_shaped).unwrap();
    owner.reconcile(&[]).unwrap();
    assert_eq!(owner.read("cache-shaped").unwrap().class,Some(Class::Cache),"cache/*, target, node_modules, .kb-bundle paths infer cache");
    assert_eq!(owner.read("evidence-shaped").unwrap().class,Some(Class::Evidence),"logs/output.jsonl infers evidence");
    // A record PAST its per-record disposal deadline, error-free (no fence
    // holds it), becomes a counted obligation in status.json v2 — census
    // only, no ladder visit needed (measure is the read-side proof).
    let t=ticket("br24613-overdue");let a=owner.allocate(&t,None).unwrap();let id=a.id.clone();let root=a.root.clone();drop(a);
    fs::write(root.join("tmp/blob"),vec![1u8;256*1024]).unwrap();
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Released{owner:attempt(&t)};
    record.disposal_deadline=Some(now_ms()-1_000);
    owner.save(&record).unwrap();
    let status=owner.measure().unwrap();
    assert!(status.overdue_disposal_records>=1,"the past-deadline unfenced record is a counted obligation ({} records)",status.overdue_disposal_records);
    assert!(status.overdue_disposal_bytes>=256*1024,"the obligations summary carries the tree's measured bytes ({} bytes)",status.overdue_disposal_bytes);
    assert!(status.class_bytes.source_wip>=256*1024,"class totals carry source_wip bytes ({:?})",status.class_bytes.source_wip);
}

#[test]
fn status_v2_is_additive_v1_files_parse_and_corrupt_files_fail_closed_br24613() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let path=owner.ledger.join("status.json");
    // v1 schema: take a REAL status file and strip exactly the v2 fields —
    // an old gateway must keep reading the same ledger.
    let mut v1:serde_json::Value=serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for field in ["class_bytes","overdue_disposal_bytes","overdue_disposal_records"] { assert!(v1.as_object_mut().unwrap().remove(field).is_some(),"the v2 field was present before the strip"); }
    fs::write(&path,serde_json::to_vec(&v1).unwrap()).unwrap();
    let status=owner.status().unwrap();
    assert_eq!(status.class_bytes,ClassTotals::default(),"v2 fields default to zeroed totals on a v1 file");
    assert_eq!(status.overdue_disposal_bytes,0);assert_eq!(status.overdue_disposal_records,0);
    // Corrupt status fails CLOSED: the read errors and admission holds.
    fs::write(&path,b"{corrupt").unwrap();
    assert!(owner.status().is_err());
    assert!(matches!(owner.admission(),Admission::Held{..}),"a corrupt inventory never reads as Open");
}

#[test]
fn a_session_at_its_class_quota_fences_its_own_new_allocation_never_the_pool_br24613() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let t=ticket("br24613-quota");
    let mut fixture=ledger_v2_record("quota-fixture",owner.allocations.join("quota-fixture"),Phase::InUse{owner:attempt(&t)});
    fixture.class=Some(Class::Ephemeral);fixture.quota_bytes=Some(Class::Ephemeral.quota_bytes());
    fixture.observed_bytes=SESSION_CLASS_QUOTA_BYTES;
    owner.save(&fixture).unwrap();
    let error=match owner.allocate(&t,None) { Err(error) => error, Ok(_) => panic!("a session at its own class quota must not grow") };
    assert!(error.contains("session class quota"),"the refusal names the session's OWN class bytes: {error}");
    // Another session's allocation is untouched: one session's quota never
    // fences the pool, the floor, or any other session (full projected-
    // headroom admission is card E/BR#24617).
    let other=ticket("br24613-other");owner.allocate(&other,None).unwrap();
    // RELEASED class bytes still count against their own session — they are
    // owed disposal, not disposed. `other` taking an 8 GiB released cache
    // record fences its OWN next allocation, while a third session stays clear.
    let mut released=fixture.clone();released.id="released-fixture".into();
    released.phase=Phase::Released{owner:attempt(&other)};
    owner.save(&released).unwrap();
    assert!(owner.allocate(&other,None).is_err(),"released class bytes are owed disposal: they hold the session's quota");
    owner.allocate(&ticket("br24613-third"),None).unwrap();
}

// BR#24611 §5.2/§5.3 (BR#24614) — the release receipt IS the disposal event.
// The finalize path hands the receipt to Owner::release, which must bind all
// three obligations BEFORE returning: the bounded evidence extraction (the
// journal store is the sink), the ephemeral+cache class disposal, and the
// per-record disposal deadline stamped from the ONE exit-time task-liveness
// verdict. A release that only flips the phase leaves every obligation to a
// ladder visit — the poll-bound pile growth this ADR exists to end.
#[test]
fn the_release_receipt_is_the_disposal_event_evidence_classes_and_deadline() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br24614-event","type":"task","status":"todo","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br24614-event");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join(".gitignore"),".quality/\n").unwrap();fs::create_dir_all(a.work.join(".quality")).unwrap();
    fs::write(a.work.join(".quality/results"),"unique measurement evidence").unwrap();
    fs::create_dir_all(a.root.join("cache/cargo")).unwrap();
    fs::write(a.root.join("cache/cargo/object"),vec![7u8;64*1024]).unwrap();
    fs::create_dir_all(a.root.join("logs")).unwrap();
    fs::write(a.root.join("logs/output.jsonl"),"{\"turn\":1}\n").unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    // The event, not a ladder visit, did the work:
    let record=owner.read(&id).unwrap();
    // (3) the exit-time liveness verdict stamped the deadline — an open,
    // unclaimed task is adoptable, so the FULL window applies;
    let deadline=record.disposal_deadline.expect("the exit event stamps the per-record deadline");
    assert!(deadline >= now_ms().saturating_add(worktree_ttl().as_millis() as u64).saturating_sub(5000),"adoptable verdict stamps the full window");
    // (1) the bounded evidence payload is in the journal store — the unique
    // ignored input AND the run log, which the class disposal is about to
    // destroy in the tree;
    let manifest:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("evidence").join(&id).join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["resource_id"],id.as_str());
    let payload=owner.ledger.join("evidence").join(&id).join("payload");
    assert_eq!(fs::read_to_string(payload.join("repo-0/.quality/results")).unwrap(),"unique measurement evidence");
    assert_eq!(fs::read_to_string(payload.join("logs/output.jsonl")).unwrap(),"{\"turn\":1}\n");
    // (2) the ephemeral+cache classes are already disposed — no ladder pass
    // was consulted;
    assert!(!root.join("cache").exists(),"cache class disposed at the event");
    assert!(!root.join("logs").exists(),"the run log dies with the ephemeral class; the store holds its copy");
    // The source_wip boundary is NOT touched by the event: the tree keeps
    // the ignored input until its stamped deadline ends retention.
    assert_eq!(fs::read_to_string(work.join(".quality/results")).unwrap(),"unique measurement evidence");
    // And the subsequent ladder pass holds the tree by policy while naming
    // the parked input, exactly as before this ADR.
    owner.reconcile(&[]).unwrap();
    assert!(root.exists());
    assert!(owner.read(&id).unwrap().error.unwrap().contains("ignored input"));
}

// BR#24611 §5.3 — a crash between the durable phase flip and the disposal
// legs (OOM, SIGKILL, power) leaves a Released record with a PARTIAL
// evidence payload and NO manifest: the manifest-last proof is absent, so
// the next event or ladder pass re-extracts from scratch — whole-file law
// means no torn file is ever trusted — and the class disposal converges
// through the same journalled state machine. The ladder is the backstop.
#[test]
fn a_crash_between_the_journal_write_and_the_disposal_heals_idempotently() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br24614-crash");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join(".gitignore"),".quality/\n").unwrap();fs::create_dir_all(a.work.join(".quality")).unwrap();
    fs::write(a.work.join(".quality/results"),"unique measurement evidence").unwrap();
    fs::create_dir_all(a.root.join("cache")).unwrap();fs::write(a.root.join("cache/object"),vec![3u8;32*1024]).unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);
    // The crash window, replayed byte-for-byte: the record flip and the
    // deadline stamp are durable (release()'s save), the extraction began
    // and tore, the manifest never landed, the class disposal never ran.
    let mut record=owner.read(&id).unwrap();
    record.phase=Phase::Released{owner:attempt(&t)};
    record.last_activity_at=now_ms();record.task_lineage=Some(t.clone());
    record.disposal_deadline=Some(now_ms().saturating_add(worktree_ttl().as_millis() as u64));
    owner.save(&record).unwrap();
    let payload=owner.ledger.join("evidence").join(&id).join("payload");
    fs::create_dir_all(payload.join("repo-0/.quality")).unwrap();
    fs::write(payload.join("repo-0/.quality/results"),"unique measurement evi").unwrap(); // torn
    // The ladder pass heals: re-extraction replaces the torn copy whole, the
    // manifest lands, the cache class is disposed, the tree stays held.
    owner.reconcile(&[]).unwrap();
    assert_eq!(fs::read_to_string(payload.join("repo-0/.quality/results")).unwrap(),"unique measurement evidence","a torn payload is never trusted: re-extracted whole");
    let manifest:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("evidence").join(&id).join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["resource_id"],id.as_str());
    assert_eq!(manifest["truncated"],false);
    assert!(!root.join("cache").exists(),"the class disposal converges on the healing pass");
    assert_eq!(fs::read_to_string(work.join(".quality/results")).unwrap(),"unique measurement evidence");
}

// BR#24611 §5.2 + BR#9843 — the reader fence binds the event disposal: a
// LIVE process under the root (a straggler shell, a log tail) vetoes the
// class disposal — the fault is recorded and the ladder heals, never a torn
// file under a live reader — while a SIGKILLed one (the OOM shape) must NOT
// hold it: after the kill and the reap, the same disposal converges on the
// next pass. Real processes, real /proc, real signals.
#[test]
fn a_live_writer_holds_the_class_disposal_and_a_sigkilled_one_releases_it() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br24614-sigkill");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    // Unpublished WIP makes the tree a source_wip boundary: its exit belongs
    // to the stamped deadline, so the class-disposal assertions below isolate
    // exactly the ephemeral class.
    fs::write(a.work.join("tracked"),"unpublished WIP").unwrap();
    fs::create_dir_all(a.root.join("cache")).unwrap();fs::write(a.root.join("cache/object"),vec![5u8;48*1024]).unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();drop(a);
    let mut straggler=std::process::Command::new("sleep").arg("30").current_dir(&root).spawn().unwrap();
    owner.release(&released(&attempt(&t))).unwrap();
    // The release effect itself is durable and never unwinds; the disposal
    // obligation faulted against the live reader and armed a retry.
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Released { .. }),"the release never unwinds on a disposal fault");
    assert!(record.error.as_deref().unwrap_or("").contains("event disposal"),"the fault is recorded for the ladder: {:?}",record.error);
    assert!(record.retry_at>0,"the ladder is armed to heal the fault");
    assert!(root.join("cache").exists(),"a live reader vetoes the class disposal");
    // The OOM shape: SIGKILL, reap, retry — the dead writer releases the
    // fence and the same pass converges.
    unsafe { libc::kill(straggler.id() as libc::pid_t, libc::SIGKILL); }
    straggler.wait().unwrap();
    let mut record=owner.read(&id).unwrap();record.retry_at=0;owner.save(&record).unwrap();
    owner.reconcile(&[]).unwrap();
    assert!(!root.join("cache").exists(),"a SIGKILLed writer never holds the class disposal");
    assert!(root.exists(),"the source_wip boundary still belongs to its stamped deadline");
}

// BR#9843 consumed by §5.2 — the fence-scoped census the disposal decision
// trusts: a fully readable same-UID census with zero fence matches is the
// kernel proof of absence; ANY visibility gap or unparseable fact is a Hold
// — never a licence to destroy. The verdicts the self-heal release (and
// through it, this card's event) are bound to.
#[test]
fn the_fence_scan_holds_on_unreadable_kernel_facts_and_frees_an_empty_census() {
    let sandbox=Sandbox::new();
    let t=ticket("br24614-scan");
    let target=super::super::writer_scan::ScanTarget::new(&attempt(&t),"token").unwrap();
    let proc_root=sandbox.0.join("fake-proc");fs::create_dir_all(&proc_root).unwrap();
    // Empty readable census: proof of absence — the disposal may proceed.
    let absent=super::super::writer_scan::scan(&proc_root,unsafe { libc::geteuid() },"boot", &target);
    assert!(matches!(absent,super::super::writer_scan::FenceScan::Absent { .. }),"an empty readable census proves absence");
    // A same-UID pid whose kernel facts cannot be parsed: Hold. Never
    // discharge on an unreadable census.
    let pid_dir=proc_root.join("4242");fs::create_dir_all(&pid_dir).unwrap();
    fs::write(pid_dir.join("stat"),"garbage").unwrap();
    let held=super::super::writer_scan::scan(&proc_root,unsafe { libc::geteuid() },"boot", &target);
    assert!(matches!(&held,super::super::writer_scan::FenceScan::Hold(reason) if reason.contains("unparseable")),"an unparseable census holds");
}

// BR#24611 §5.2 — SUPERSEDE: the exit-time verdict finds the task claimed by
// a newer session. The released tree's deadline stamps to now+grace (the
// short bounded window), NOT the full adoption TTL — a full TTL for value
// the hub already proved stale is the pile growth this ADR ends. And the
// stamped deadline is the clock that ends retention: once the grace lapses,
// the ladder exits the stale tree through the recorded discard WITHOUT the
// legacy affinity clock ever expiring — with the extracted evidence
// surviving the removal in the journal store.
#[test]
fn a_superseded_session_stamps_the_short_grace_and_exits_without_the_full_ttl() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br24614-supersede","type":"task","status":"in_progress","meta":{"session":"dispatch-newer"}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br24614-supersede");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join(".gitignore"),".quality/\n").unwrap();fs::create_dir_all(a.work.join(".quality")).unwrap();
    fs::write(a.work.join(".quality/results"),"superseded unique evidence").unwrap();
    fs::write(a.work.join("tracked"),"stale WIP").unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();let root=a.root.clone();let work=a.work.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    let record=owner.read(&id).unwrap();
    let deadline=record.disposal_deadline.expect("the supersede verdict stamps a deadline");
    let grace=disposal_grace().as_millis() as u64;
    assert!(deadline <= now_ms().saturating_add(grace).saturating_add(5000),"supersede stamps the SHORT grace");
    assert!(deadline < now_ms().saturating_add(worktree_ttl().as_millis() as u64).saturating_sub(60_000),"grace is strictly shorter than the adoptable window");
    assert!(record.retained_value.as_deref().unwrap_or("").contains("supersede grace"),"the signal names the supersede: {:?}",record.retained_value);
    // The grace lapses (modelled by advancing the stamp): the ladder exits
    // the stale tree — the affinity clock (last_activity_at, just stamped
    // fresh at release) never expired; the per-record deadline drove it.
    let mut record=owner.read(&id).unwrap();record.disposal_deadline=Some(now_ms()+1);owner.save(&record).unwrap();
    owner.reconcile(&[]).unwrap();
    let record=owner.read(&id).unwrap();
    assert!(matches!(record.phase,Phase::Removed { .. }),"the superseded tree exits at its deadline, not at the TTL");
    assert!(!root.exists());
    assert!(!work.join(".quality/results").exists());
    // The bytes survive where the ADR puts them: the journal store holds the
    // extraction, and the discard receipt records that it does.
    let payload=owner.ledger.join("evidence").join(&id).join("payload");
    assert_eq!(fs::read_to_string(payload.join("repo-0/.quality/results")).unwrap(),"superseded unique evidence");
    let discard:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("discards").join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(discard["evidence_extracted"],true,"the discard receipt carries the extraction proof");
}

// BR#24611 §5.3 — the cap is a WHOLE-FILE law: a file that does not fit the
// remaining evidence budget is refused whole (never a torn copy), the
// refusal is recorded in the manifest (never silent), and the refusals do
// not poison the budget — smaller entries and the run log still land. The
// oversized file is modelled sparse (set_len): the cap reads sizes, so the
// test pays no disk.
#[test]
fn the_evidence_cap_refuses_whole_files_records_truncation_and_never_tears() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    let t=ticket("br24614-cap");
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join(".gitignore"),".quality/\n").unwrap();fs::create_dir_all(a.work.join(".quality")).unwrap();
    let huge=fs::File::create(a.work.join(".quality/huge.bin")).unwrap();
    huge.set_len(Class::Evidence.quota_bytes()+1024).unwrap();drop(huge);
    fs::write(a.work.join(".quality/small"),"precise").unwrap();
    fs::create_dir_all(a.root.join("logs")).unwrap();
    fs::write(a.root.join("logs/output.jsonl"),vec![0u8;1024]).unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    let manifest:serde_json::Value=serde_json::from_slice(&fs::read(owner.ledger.join("evidence").join(&id).join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["cap_bytes"],Class::Evidence.quota_bytes());
    assert_eq!(manifest["truncated"],true,"the cap refusal is recorded, never silent");
    let truncated=manifest["truncated_entries"].as_array().unwrap();
    assert!(truncated.iter().any(|p| p.as_str().unwrap_or("").ends_with(".quality/huge.bin")),"the refused file is named: {truncated:?}");
    assert_eq!(manifest["entries_count"],2,"the refusals do not poison the budget: small + run log copied");
    assert_eq!(manifest["copied_bytes"],7+1024);
    let payload=owner.ledger.join("evidence").join(&id).join("payload");
    assert!(!payload.join("repo-0/.quality/huge.bin").exists(),"a refusal is never a torn copy");
    assert_eq!(fs::read_to_string(payload.join("repo-0/.quality/small")).unwrap(),"precise");
    assert_eq!(fs::read(payload.join("logs/output.jsonl")).unwrap().len(),1024);
}

// BR#25360 — the evidence retention root-fix. The store dedups content;
// the verdict lands via the exit liveness; the sweep bounds accumulation.

fn sha256_of_file(path:&std::path::Path)->String{
    let mut state=Sha256::new();
    state.update(&fs::read(path).unwrap());
    state.finish_hex()
}

#[test]
fn sha256_known_answer_vectors() {
    let mut state=crate::dispatch::workspace::Sha256::new();
    assert_eq!(state.finish_hex(),"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","empty input (FIPS 180-4)");
    let mut state=crate::dispatch::workspace::Sha256::new();
    state.update(b"abc");
    assert_eq!(state.finish_hex(),"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","'abc'");
    let mut state=crate::dispatch::workspace::Sha256::new();
    state.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
    assert_eq!(state.finish_hex(),"248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1","the 448-bit vector exercises padding across block boundaries");
    let mut state=crate::dispatch::workspace::Sha256::new();
    for _ in 0..1000 { state.update(&[b'a';1000]); } // 1,000,000 x 'a' in non-64-multiple chunks
    assert_eq!(state.finish_hex(),"cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0","the million-'a' vector exercises chunked updates");
}

fn evidence_manifest_value(owner:&Owner,id:&str)->serde_json::Value{
    serde_json::from_slice(&fs::read(owner.ledger.join("evidence").join(id).join("manifest.json")).unwrap()).unwrap()
}
fn evidence_payload_dir(owner:&Owner,id:&str)->std::path::PathBuf{ owner.ledger.join("evidence").join(id).join("payload") }
fn backdate_mtime(path:&std::path::Path,seconds_ago:i64){
    let cpath=std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    let now=unsafe{libc::time(std::ptr::null_mut())};
    let times=[libc::timeval{tv_sec:now-seconds_ago,tv_usec:0},libc::timeval{tv_sec:now-seconds_ago,tv_usec:0}];
    let rc=unsafe{libc::utimes(cpath.as_ptr(),times.as_ptr())};
    assert_eq!(rc,0,"utimes backdate on {}",path.display());
}

/// The measured leak shape: identical ignored binaries per capture. Two
/// captures of the same task with byte-identical big files must produce ONE
/// store blob and payload trees that hold LINKS to it — the second capture
/// pays a hash read, not the bytes.
#[test]
fn evidence_capture_dedups_identical_layers_through_the_shared_store() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    fs::write(source.join(".gitignore"),"blob.bin\n").unwrap();
    git(&source,&["add",".gitignore"]).unwrap();
    git(&source,&["commit","-m","Declare layer binaries ignored"]).unwrap();
    let store=owner.ledger.join("evidence-store");
    let big=vec![7u8;1024*1024];
    let mut ids=Vec::new();
    for session in ["attempt-1","attempt-2"] {
        let t=Ticket{task_id:"br25360-dedup".into(),session:session.into()};
        let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
        fs::write(a.work.join("blob.bin"),&big).unwrap();
        a.bind(&attempt(&t)).unwrap();drop(a);
        owner.release(&released(&attempt(&t))).unwrap();
        ids.push(journal::stable_key(&[&t.task_id,&t.session]));
    }
    let first=evidence_manifest_value(&owner,&ids[0]);let second=evidence_manifest_value(&owner,&ids[1]);
    assert_eq!(first["dedup_hits"],0,"the first capture pays the store write");
    assert_eq!(second["dedup_bytes"],1024*1024,"the second capture's identical content is a dedup hit: {:?}",second);
    assert_eq!(second["dedup_hits"],1);
    // ONE blob for the shared content, linked from both payloads.
    let mut blobs=Vec::new();
    for shard in fs::read_dir(&store).unwrap() { for blob in fs::read_dir(shard.unwrap().path()).unwrap() { blobs.push(blob.unwrap().path()); } }
    assert_eq!(blobs.len(),1,"identical content is stored once: {:?}",blobs);
    let link_a=evidence_payload_dir(&owner,&ids[0]).join("repo-0/blob.bin");
    let link_b=evidence_payload_dir(&owner,&ids[1]).join("repo-0/blob.bin");
    assert_eq!(sha256_of_file(&link_a),sha256_of_file(&blobs[0]),"the payload link reads the stored content");
    let meta_a=fs::symlink_metadata(&link_a).unwrap();let meta_b=fs::symlink_metadata(&link_b).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(meta_a.ino(),meta_b.ino(),"both payload trees hardlink the same blob (dedup, not two copies)");
    assert!(meta_b.nlink()>=2,"the store blob counts its payload links");
}

/// Verdict-lifecycle retention: the exit-time GONE verdict (task closed) is
/// the verdict landing — the just-released capture stays, the task's OLDER
/// captures compact immediately, no sweep wait, no extra hub exchange.
#[test]
fn verdict_gone_compacts_older_task_evidence_at_the_exit() {
    let sandbox=Sandbox::new();let mut owner=sandbox.owner();
    let hub=Hub::new(|request| if request["params"]["name"]=="get_artefact" {
        Some(json!({"id":"br25360-verdict","type":"task","status":"done","meta":{}}))
    } else { None });
    owner.cfg.url=hub.url.clone();
    ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    fs::write(source.join(".gitignore"),"blob.bin\n").unwrap();
    git(&source,&["add",".gitignore"]).unwrap();
    git(&source,&["commit","-m","Declare layer binaries ignored"]).unwrap();
    for (index,session) in ["attempt-1","attempt-2"].into_iter().enumerate() {
        let t=Ticket{task_id:"br25360-verdict".into(),session:session.into()};
        let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
        fs::write(a.work.join("blob.bin"),vec![index as u8;4096]).unwrap();
        a.bind(&attempt(&t)).unwrap();drop(a);
        owner.release(&released(&attempt(&t))).unwrap();
    }
    let older=journal::stable_key(&["br25360-verdict","attempt-1"]);
    let newer=journal::stable_key(&["br25360-verdict","attempt-2"]);
    assert!(evidence_manifest_value(&owner,&older).get("compacted_at").is_some(),"the superseded attempt's evidence compacted at the newer exit");
    assert!(!evidence_payload_dir(&owner,&older).exists(),"the compacted payload is gone");
    assert_eq!(evidence_manifest_value(&owner,&older)["resource_id"],older.as_str(),"the manifest (the durable record) survives compaction");
    assert!(evidence_payload_dir(&owner,&newer).join("repo-0/blob.bin").exists(),"the terminal attempt's fresh capture stays");
}

/// The sweep's latest-N bound: three captures of one task converge to the
/// newest two; the compacted one keeps its manifest, loses its payload.
#[test]
fn the_sweep_keeps_latest_n_captures_per_task_and_stamps_compaction() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    fs::write(source.join(".gitignore"),"blob.bin\n").unwrap();
    git(&source,&["add",".gitignore"]).unwrap();
    git(&source,&["commit","-m","Declare layer binaries ignored"]).unwrap();
    let mut ids=Vec::new();
    for (index,session) in ["attempt-1","attempt-2","attempt-3"].into_iter().enumerate() {
        let t=Ticket{task_id:"br25360-latestn".into(),session:session.into()};
        let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
        fs::write(a.work.join("blob.bin"),vec![index as u8+1;4096]).unwrap();
        a.bind(&attempt(&t)).unwrap();drop(a);
        owner.release(&released(&attempt(&t))).unwrap();
        ids.push(journal::stable_key(&[&t.task_id,&t.session]));
    }
    owner.compact_evidence().unwrap();
    let compacted=ids.iter().filter(|id| evidence_manifest_value(&owner,id).get("compacted_at").is_some()).count();
    assert_eq!(compacted,1,"latest-N=2 keeps the two newest captures: {:?}",ids.iter().map(|id| (id,evidence_manifest_value(&owner,id).get("compacted_at").is_some())).collect::<Vec<_>>());
    for id in &ids {
        let manifest=evidence_manifest_value(&owner,id);
        assert_eq!(manifest["resource_id"],id.as_str(),"the manifest always survives");
        if manifest.get("compacted_at").is_some() { assert!(!evidence_payload_dir(&owner,id).exists(),"compacted payload removed"); }
        else { assert!(evidence_payload_dir(&owner,id).join("repo-0/blob.bin").exists(),"retained capture keeps its payload"); }
    }
    // Idempotent: a second sweep converges to the same end state, no faults.
    owner.compact_evidence().unwrap();
    assert_eq!(ids.iter().filter(|id| evidence_manifest_value(&owner,id).get("compacted_at").is_some()).count(),1);
}

/// The TTL backstop: a capture past the retention window compacts even at
/// rank 1 — a task that never exits cleanly still cannot accumulate.
#[test]
fn the_ttl_backstop_compacts_a_stale_capture_even_at_rank_one() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    fs::write(source.join(".gitignore"),"blob.bin\n").unwrap();
    git(&source,&["add",".gitignore"]).unwrap();
    git(&source,&["commit","-m","Declare layer binaries ignored"]).unwrap();
    let t=Ticket{task_id:"br25360-ttl".into(),session:"attempt-1".into()};
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join("blob.bin"),vec![9u8;4096]).unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    // Backdate the capture's `at` beyond the 6h TTL.
    let manifest_path=owner.ledger.join("evidence").join(&id).join("manifest.json");
    let mut manifest=evidence_manifest_value(&owner,&id);
    manifest["at"]=json!(manifest["at"].as_u64().unwrap()-7*3600*1000);
    fs::write(&manifest_path,serde_json::to_vec(&manifest).unwrap()).unwrap();
    owner.compact_evidence().unwrap();
    assert!(evidence_manifest_value(&owner,&id).get("compacted_at").is_some(),"the stale capture compacts despite being the task's newest");
    assert!(!evidence_payload_dir(&owner,&id).exists());
    assert_eq!(evidence_manifest_value(&owner,&id)["task"],"br25360-ttl");
}

/// Crash mid-capture: a manifest-less evidence dir is a dead capture; past
/// the capture grace the sweep removes it whole — no orphaned partial
/// payload above any retention bound. A fresh manifest-less dir (a LIVE
/// capture) is never touched.
#[test]
fn the_sweep_removes_crash_orphaned_captures_but_never_a_live_one() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();
    let dead=owner.ledger.join("evidence").join("dead-capture");
    fs::create_dir_all(dead.join("payload/repo-0")).unwrap();
    fs::write(dead.join("payload/repo-0/partial.bin"),vec![0u8;1024]).unwrap();
    let live=owner.ledger.join("evidence").join("live-capture");
    fs::create_dir_all(live.join("payload")).unwrap();
    fs::write(live.join("payload/partial.bin"),vec![0u8;1024]).unwrap();
    backdate_mtime(&dead,2*3600);
    owner.compact_evidence().unwrap();
    assert!(!dead.exists(),"the orphaned dead capture is removed whole");
    assert!(live.exists(),"a live capture inside the grace window is untouched");
    assert!(live.join("payload/partial.bin").exists());
}

/// Store GC: when the last capture referencing a blob compacts, the blob
/// (nlink back to 1, past the grace window) unlinks — the store never
/// accumulates dead content. A YOUNG nlink==1 blob (a capture mid-link)
/// survives the grace window.
#[test]
fn the_store_gc_unlinks_blobs_whose_last_capture_compacted() {
    let sandbox=Sandbox::new();let owner=sandbox.owner();ready(&owner);
    let source=crate::checkpoint::tests::init(&sandbox.0);
    fs::write(source.join(".gitignore"),"blob.bin\n").unwrap();
    git(&source,&["add",".gitignore"]).unwrap();
    git(&source,&["commit","-m","Declare layer binaries ignored"]).unwrap();
    let t=Ticket{task_id:"br25360-gc".into(),session:"attempt-1".into()};
    let a=owner.allocate(&t,Some(source.to_str().unwrap())).unwrap();configure(&a.work,&sandbox.0);
    fs::write(a.work.join("blob.bin"),vec![3u8;8192]).unwrap();
    a.bind(&attempt(&t)).unwrap();let id=a.id.clone();drop(a);
    owner.release(&released(&attempt(&t))).unwrap();
    let store=owner.ledger.join("evidence-store");
    let blob=||{let mut found=None;for shard in fs::read_dir(&store).unwrap(){for b in fs::read_dir(shard.unwrap().path()).unwrap(){found=Some(b.unwrap().path());}}found};
    assert!(blob().is_some(),"the capture published its blob");
    // A YOUNG blob with nlink==1 (if the payload link somehow dropped) is
    // grace-protected: compaction alone must not unlink it this sweep.
    fs::remove_file(evidence_payload_dir(&owner,&id).join("repo-0/blob.bin")).unwrap();
    owner.compact_evidence().unwrap();
    assert!(blob().is_some(),"a young blob survives the GC grace window");
    // Past the grace window the unreferenced blob unlinks.
    backdate_mtime(&blob().unwrap(),2*3600);
    owner.compact_evidence().unwrap();
    assert!(blob().is_none(),"the unreferenced blob is gone from the store");
}

use super::*;

#[test]
fn answers_are_read_past_other_lines() {
    let out = "PASS  something\r\nrx-pick ok\r\nrx-pick type 2\r\nrx-pick path C:\\a b\\x.txt\r\nrx-pick path C:\\y.txt\r\n";
    assert_eq!(parse_answer(out), Answer::Picked(vec![PathBuf::from(r"C:\a b\x.txt"), PathBuf::from(r"C:\y.txt")], 2));
    assert_eq!(parse_answer("rx-pick cancel\n"), Answer::Cancel);
    assert_eq!(parse_answer(""), Answer::Failed); // it crashed: Windows' dialog instead
    assert_eq!(parse_answer("rx-pick ok\n"), Answer::Failed); // ok with nothing picked is no answer
}

#[test]
fn arguments_say_what_the_program_asked_for() {
    let types = vec![("Images".to_string(), "*.png;*.jpg".to_string()), ("All".to_string(), "*.*".to_string())];
    let a = Ask { save: false, opts: FOS_PICKFOLDERS | FOS_ALLOWMULTISELECT, types: &types, type_ix: 2, folder: Some(Path::new(r"C:\x")), default_folder: None, name: Some(""), title: Some("Pick"), ok: None, ext: None, owner: 42, app: "Claude" };
    let v: Vec<String> = pick_args(&a).into_iter().map(|s| s.to_string_lossy().into_owned()).collect();
    assert_eq!(v, ["--pick", "folders", "--multi", "--dir", r"C:\x", "--title", "Pick", "--type", "Images\t*.png;*.jpg", "--type", "All\t*.*", "--type-index", "2", "--owner", "42", "--app", "Claude"]);
    let a = Ask { save: true, opts: FOS_OVERWRITEPROMPT | FOS_ALLOWMULTISELECT, types: &[], type_ix: 0, folder: None, default_folder: None, name: Some("a.txt"), title: None, ok: None, ext: Some("txt"), owner: 0, app: "" };
    let v: Vec<String> = pick_args(&a).into_iter().map(|s| s.to_string_lossy().into_owned()).collect();
    assert_eq!(v, ["--pick", "save", "--overwrite", "--name", "a.txt", "--ext", "txt"]); // never several files to save
}

fn com() { unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); } }

fn make<T: Interface>(clsid: GUID) -> T {
    unsafe {
        let mut cf: *mut c_void = ptr::null_mut();
        DllGetClassObject(&clsid, &IClassFactory::IID, &mut cf).ok().unwrap();
        IClassFactory::from_raw(cf).CreateInstance::<_, T>(None).unwrap()
    }
}

fn windows_only(d: &IFileDialog) -> bool {
    let p = d.as_raw() as *const Dlg;
    unsafe { (*p).c.st.borrow().windows }
}

#[test]
fn the_object_answers_as_an_open_or_a_save_dialog() {
    com();
    let o: IFileDialog = make(OPEN_CLSID);
    assert!(o.cast::<IFileOpenDialog>().is_ok());
    assert!(o.cast::<IFileSaveDialog>().is_err());
    assert!(o.cast::<IFileDialog2>().is_ok() && o.cast::<IFileDialogCustomize>().is_ok() && o.cast::<IObjectWithSite>().is_ok());
    // one object: every interface leads back to the same IUnknown
    let u1: IUnknown = o.cast().unwrap();
    let u2: IUnknown = o.cast::<IFileDialogCustomize>().unwrap().cast().unwrap();
    assert_eq!(u1.as_raw(), u2.as_raw());
    let s: IFileDialog = make(SAVE_CLSID);
    assert!(s.cast::<IFileSaveDialog>().is_ok() && s.cast::<IFileOpenDialog>().is_err());
    assert!(!windows_only(&o) && !windows_only(&s));
}

#[test]
fn settings_reach_windows_dialog_too() {
    com();
    let o: IFileDialog = make(OPEN_CLSID);
    unsafe {
        o.SetOptions(FOS_FORCEFILESYSTEM | FOS_ALLOWMULTISELECT).unwrap(); // (Windows refuses file types once FOS_PICKFOLDERS is on)
        assert!(o.GetOptions().unwrap().0 & FOS_ALLOWMULTISELECT.0 != 0);
        o.SetFileName(w!("x.txt")).unwrap();
        let spec = [COMDLG_FILTERSPEC { pszName: w!("Text"), pszSpec: w!("*.txt") }];
        o.SetFileTypes(&spec).unwrap();
        o.SetFileTypeIndex(1).unwrap();
        assert_eq!(o.GetFileTypeIndex().unwrap(), 1);
        // a folder of our own: on CI %TEMP% is a short 8.3 path (RUNNER~1), and the shell answers with the long one
        let dir = std::env::temp_dir().join(format!("rx-dialog-folder-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        o.SetFolder(&item(&dir, false).unwrap()).unwrap();
        let p = o.as_raw() as *const Dlg;
        let st = (*p).c.st.borrow();
        assert_eq!(st.types, [("Text".to_string(), "*.txt".to_string())]);
        assert_eq!(st.name.as_deref(), Some("x.txt"));
        assert_eq!(st.folder.as_deref().and_then(Path::file_name), dir.file_name(), "{:?}", st.folder);
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn own_controls_or_unknown_interfaces_leave_it_to_windows() {
    com();
    let o: IFileDialog = make(OPEN_CLSID);
    unsafe { o.cast::<IFileDialogCustomize>().unwrap().SetControlLabel(1, w!("x")).ok() }; // not a control of its own yet
    assert!(!windows_only(&o));
    unsafe { o.cast::<IFileDialogCustomize>().unwrap().AddCheckButton(7, w!("Read only"), false).unwrap() };
    assert!(windows_only(&o));
    let o: IFileDialog = make(OPEN_CLSID);
    assert!(o.cast::<IAgileObject>().is_err() && !windows_only(&o)); // COM's own questions: a plain no
    // IServiceProvider: Windows' dialog has it, we do not
    if o.cast::<windows::Win32::System::Com::IServiceProvider>().is_ok() { assert!(windows_only(&o)); }
}

#[test]
fn a_path_to_be_saved_need_not_exist() {
    com();
    let p = std::env::temp_dir().join(format!("rx-dialog-none-{}.txt", std::process::id()));
    assert!(item(&p, false).is_err());
    let i = item(&p, true).unwrap();
    assert_eq!(path_of(&i).unwrap().file_name(), p.file_name());
    let a = items(&[p.clone()], true).unwrap();
    assert_eq!(unsafe { a.GetCount() }.unwrap(), 1);
}

/// The whole way: the dialog runs rust-explorer in pick mode with a script that picks a file; the program gets it.
#[test]
fn show_picks_through_rust_explorer() {
    com();
    let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"..\..\target\debug\rust-explorer.exe");
    if !exe.is_file() { eprintln!("skipped: no {}", exe.display()); return; }
    let dir = std::env::temp_dir().join(format!("rx-dialog-show-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    std::fs::write(dir.join("b.png"), "b").unwrap();
    let script = dir.join("pick.test");
    std::fs::write(&script, "check names == a.txt\nkey down\nkey enter\n").unwrap();
    unsafe {
        std::env::set_var("RX_DIALOG_EXE", &exe);
        std::env::set_var("RX_DIALOG_SCRIPT", &script);
        let o: IFileDialog = make(OPEN_CLSID);
        o.SetFolder(&item(&dir, false).unwrap()).unwrap();
        let spec = [COMDLG_FILTERSPEC { pszName: w!("Text"), pszSpec: w!("*.txt") }, COMDLG_FILTERSPEC { pszName: w!("All"), pszSpec: w!("*.*") }];
        o.SetFileTypes(&spec).unwrap();
        o.Show(None).unwrap();
        let got = path_of(&o.GetResult().unwrap()).unwrap();
        assert_eq!(got.file_name().unwrap(), "a.txt");
        assert_eq!(o.GetFileTypeIndex().unwrap(), 1);
        std::env::remove_var("RX_DIALOG_SCRIPT");
        std::env::remove_var("RX_DIALOG_EXE");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

Disclaimer: All of the committed codes in this fork are AI generated. 

# What's new in this fork
The original image viewer was an excellent starting points: very fast, compact, modern and functional.

This fork contains some improvements and modifications based on personal perference and workflow style.

### [New] Support viewing images inside ZIP and RAR archives
- Images are decoded in memory without extraction to disk.
- After delete, automatically opens the next visible ZIP file in the same folder.
- Thumbnails of cover images of all other archive files of the same folder in the sidebar.

### [New] On screen information panel display 
- OSD in the lower corner.
- Clicking on the OSD brings out file selection dialog.

### [New Workflow] Added /.github/workflows/build.yml 
- For Github Actions to build executables on workflow_dispatch by manual trigger.
- Latest executable can be downloaded from (>)Actions tab at the top of this repository.
- Executable files generated on Github by Github, much safer.

### [Minor changes] Removed toolbar in full screen mode

### [Minor changes] Added/changed key/mouse bindings
- [PgUp][PgDn] = Page up/down
- [+][-] = Zoom
- [F5] [middle-click] = Full screen toggle
- [Home][End] = First or Last page
- [F11] was already used for windowed/maximized toggle by OS/DE.
- [1]to[9] quick jumping to 10% to 90% position within curent folder/archive.
- [Q][W] adjust frame display delay when skimming.
  
# Work in progress:
- [] Keyboard [A] slideshow mode toggle, auto loop.
- [] Jump to next folder/archive when going out of bound.	
- [Done] log filename of deleted file to ~/recycled_by_image_viewer.log
- [Done] add "show source folder" to right mouse click menu
- [Done] Display quick guide in welcome screen.
- [Skip] Auto maximize window on launch
- [Skip] Auto continue from last session on launch => Use path in command line argument instead. 

Disclaimer: All of the committed the codes in this fork are AI generated. 

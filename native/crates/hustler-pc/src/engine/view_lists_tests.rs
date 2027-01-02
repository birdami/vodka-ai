use super::*;

const ENTRY: usize = 24;
const STRIDE: usize = 0x40;

/// An image with the engine's globals at the table's places made small, one pool, one view with a list, and a map of two groups.
struct World {
    image: Vec<u64>,
    objects: Vec<u64>,
    _about: Vec<u64>,
    _generations: Vec<u32>,
    groups: Vec<u64>,
    list: Vec<u64>,
    view: Vec<u64>,
    v: ViewItems,
}

const LISTS: usize = 0x100;
const MAP: usize = 0x40;
const POOLS: usize = 0x200;
const VIEW: usize = 3;
const POOL: usize = 5;

impl World {
    fn new(objects: usize) -> World {
        let v = ViewItems { lists: LISTS, map: MAP, pools: POOLS, ..larp_game::hooks::hooks(crate::title::BUILD).unwrap().heap_events.unwrap().view_items };
        assert_eq!((v.entry, v.map_group), (ENTRY, 0x90));
        let mut w = World {
            image: vec![0; 0x400 / 8],
            objects: vec![0; objects * STRIDE / 8],
            _about: vec![0; 8],
            _generations: (0..objects as u32).map(|k| (k + 1) << 17).collect(),
            groups: vec![0; 2 * v.map_group / 8],
            list: Vec::new(),
            view: vec![0; 0x200 / 8],
            v,
        };
        let first = w.objects.as_ptr() as usize;
        // SAFETY (all of it): within the vectors above.
        unsafe {
            for k in 0..objects {
                ((first + k * STRIDE + v.pool_at) as *mut u8).write(POOL as u8);
            }
            let about = w._about.as_mut_ptr() as usize;
            (about as *mut usize).write(first);
            ((about + v.pool_stride_at) as *mut u32).write(STRIDE as u32);
            ((about + v.pool_generations_at) as *mut usize).write(w._generations.as_ptr() as usize);
            let image = w.image.as_mut_ptr() as usize;
            ((image + POOLS + 8 * POOL) as *mut usize).write(about);
            ((image + MAP) as *mut u32).write(2);
            ((image + MAP + 8) as *mut usize).write(w.groups.as_ptr() as usize);
            for group in 0..2 {
                ((w.groups.as_mut_ptr() as usize + group * v.map_group) as *mut [u8; 16]).write([EMPTY; 16]);
            }
            ((w.view.as_mut_ptr() as usize + v.view_at) as *mut i32).write(VIEW as i32);
        }
        w
    }

    fn image(&self) -> usize {
        self.image.as_ptr() as usize
    }

    fn object(&self, k: usize) -> usize {
        self.objects.as_ptr() as usize + k * STRIDE
    }

    /// As the engine puts a key into the map.
    fn insert(&mut self, key: u32) {
        let (from, mark) = place(key);
        for k in 0..2 {
            let group = self.groups.as_mut_ptr() as usize + self.v.map_group * ((from + k) & 1) as usize;
            // SAFETY: one of the two groups.
            unsafe {
                let marks: [u8; 16] = (group as *const [u8; 16]).read();
                if let Some(i) = marks.iter().position(|&m| m == EMPTY) {
                    ((group + i) as *mut u8).write(mark);
                    ((group + 16 + 8 * i) as *mut u32).write(key);
                    return;
                }
            }
        }
        panic!("the map is full");
    }

    fn lists(&mut self, objects: &[usize]) {
        self.list = objects.iter().enumerate().flat_map(|(k, &object)| [object as u64, 0, k as u64]).collect();
        let list = self.image.as_mut_ptr() as usize + LISTS + self.v.list_stride * VIEW;
        // SAFETY: within the image.
        unsafe {
            ((list + self.v.count_at) as *mut u32).write(objects.len() as u32);
            ((list + self.v.entries_at) as *mut usize).write(self.list.as_ptr() as usize);
        }
    }

    /// The list as it stands: where it is, and the third word of each entry.
    fn seen(&self) -> (usize, Vec<u64>) {
        let list = self.image() + LISTS + self.v.list_stride * VIEW;
        // SAFETY: as it was written by `lists` or the code under test.
        unsafe {
            let count = ((list + self.v.count_at) as *const u32).read_volatile() as usize;
            let at = ((list + self.v.entries_at) as *const usize).read_volatile();
            (at, (0..count).map(|k| ((at + k * ENTRY + 16) as *const u64).read()).collect())
        }
    }

    fn finish(&self) -> (usize, Vec<u64>) {
        let mut seen = None;
        // SAFETY: the world above is laid out as the table says.
        let answer = unsafe {
            finish(&self.v, self.image(), self.view.as_ptr() as usize, |view| {
                assert_eq!(view, self.view.as_ptr() as usize);
                seen = Some(self.seen());
                7
            })
        };
        assert_eq!(answer, 7);
        seen.unwrap()
    }
}

#[test]
fn a_view_whose_objects_are_all_held_keeps_the_engines_list() {
    let mut w = World::new(4);
    for k in 0..4 {
        // SAFETY: an object of the world.
        let key = unsafe { key_of(&w.v, w.image(), w.object(k)) }.unwrap();
        assert_eq!(key, k as u32 | (POOL as u32) << 17 | (k as u32 + 1) << 22, "index, pool and generation");
        w.insert(key);
    }
    w.insert(NO_OBJECT);
    w.lists(&[w.object(0), w.object(3), 0, w.object(1)]);
    assert_eq!(w.finish(), (w.list.as_ptr() as usize, vec![0, 1, 2, 3]));
}

#[test]
fn an_object_the_map_misses_is_left_out_and_the_list_is_put_back() {
    let mut w = World::new(4);
    for k in [0, 2] {
        // SAFETY: an object of the world.
        let key = unsafe { key_of(&w.v, w.image(), w.object(k)) }.unwrap();
        w.insert(key);
    }
    w.lists(&[w.object(0), w.object(1), w.object(2), w.object(3)]);
    let (at, kept) = w.finish();
    assert_ne!(at, w.list.as_ptr() as usize);
    assert_eq!(kept, [0, 2]);
    assert_eq!(w.seen(), (w.list.as_ptr() as usize, vec![0, 1, 2, 3]));
}

#[test]
fn a_full_map_without_the_key_ends_the_search() {
    let mut w = World::new(1);
    (0..32).for_each(|k| w.insert(0x100 + k));
    // SAFETY: the world's map.
    unsafe {
        assert!((0..32).all(|k| holds(&w.v, w.image(), 0x100 + k)));
        assert!(!holds(&w.v, w.image(), 0x200));
    }
    w.lists(&[w.object(0)]);
    assert!(w.finish().1.is_empty());
}

#[test]
fn an_empty_list_and_a_view_without_a_number_are_the_jobs_own() {
    let mut w = World::new(1);
    w.lists(&[]);
    assert!(w.finish().1.is_empty());
    w.lists(&[w.object(0)]);
    // SAFETY: the view's number.
    unsafe { ((w.view.as_mut_ptr() as usize + w.v.view_at) as *mut i32).write(-1) };
    assert_eq!(w.finish(), (w.list.as_ptr() as usize, vec![0]));
}

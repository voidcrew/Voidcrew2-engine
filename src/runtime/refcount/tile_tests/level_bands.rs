use super::*;
use crate::engine::level::{Cell as TileCell, ColumnData, LevelData, LookKey};
use std::time::Instant;

fn synthetic(width: u16, height: u16, class: u32) -> LevelData {
    let n = usize::from(width) * usize::from(height);
    LevelData {
        width, height, classes: vec![class], area_keys: vec![0, 1],
        looks: vec![LookKey { class, image: 0, junction: 0, variant: 0 }],
        cells: (0..n).map(|i| TileCell { area: (i % 7 == 0) as u16, ..TileCell::default() }).collect(),
        columns: vec![ColumnData { name: "name", bytes: (0..n).map(|i| (i % 11) as u8).collect() }],
    }
}

#[test]
#[ignore = "single-run 255x255x3 level probe"]
fn synthetic_level_stack() {
    with_tiles(|vm, tiles, proto| {
        tiles.resize_xy(255, 255);
        tiles.grow_z(3, proto);
        vm.world.grid.borrow_mut().dimensions = (255, 255, 3);
        bind(vm, "name", "u8");
        let areas = [(0, proto.area), (1, vm.heap().alloc(vm.world.default_area, &[]))];
        let mut elapsed = Vec::new();
        for z in (1..=3).rev() {
            let data = synthetic(255, 255, proto.class);
            let start = Instant::now();
            let stats = level::install(vm, z, 1, 1, data, &areas).unwrap();
            elapsed.push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(stats.tiles, 65025);
        }
        eprintln!("synthetic 255x255x3 commit VM ms {elapsed:?} total {}", elapsed.iter().sum::<f64>());
        elapsed.clear();
        for z in (1..=3).rev() {
            let start = Instant::now();
            level::release(vm, z, 1, 1, 255, 255, proto).unwrap();
            elapsed.push(start.elapsed().as_secs_f64() * 1000.);
        }
        eprintln!("synthetic release VM ms {elapsed:?} total {}", elapsed.iter().sum::<f64>());
    });
}

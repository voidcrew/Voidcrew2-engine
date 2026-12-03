use super::{
    doc::{Grid, Names, Node},
    expr::{Cell, Expr, Scope},
    seam::{Env, Layers, Site},
};
fn names() -> Names {
    Names::from_doc(&Node::json(r#"{
        "levels":["upper","lower"],"kinds":{"upper":["rock","mud"],"lower":["sand","rock","ice"]},
        "sets":{"wet":["upper.mud","lower.ice"]},"params":{"rate":[1,2,3]},
        "layers":{"fields":["height"],"sites":["wells"],"tags":{"tint":{"levels":["upper"],"values":["gray","blue"]}}}
    }"#).unwrap()).unwrap()
}
#[test]
fn grammar_scope_offsets_and_edges() {
    let n = names();
    let mut layers = Layers::new(&n, 3, 2);
    layers
        .field_mut(0)
        .copy_from_slice(&[1., 2., 3., 4., 5., 6.]);
    layers.kinds_mut(1)[2] = 2;
    layers.kinds_mut(0)[1] = 1;
    layers.sites_mut(0).push(Site {
        level: 0,
        x: 2,
        y: 2,
        attrs: [0.; 4],
    });
    let env = Env {
        names: &n,
        w: 3,
        h: 2,
        band: 1,
        seed: 41,
        stream: 76,
        params: &[2.],
    };
    let c = Cell {
        locals: &[1.],
        anchor: Some((1, 2)),
        ..Cell::new(&layers, &env, 0, 2, 1)
    };
    let eval = |s| {
        Expr::compile(
            s,
            &n,
            &Scope {
                level: Some(0),
                locals: &["shift"],
            },
        )
        .unwrap()
        .eval(&c)
    };
    for (s, v) in [
        ("not 1 + 2 * 3 == 8 and 9 % 4 == 1 or 0", 1.),
        ("10 - 3 - 2", 5.),
        ("-2 * (3 + 4) / 0", 0.),
        ("rand() == rand(0)", 1.),
        ("run(1,0,1,9)", 9.),
        ("height[shift,1]", 6.),
        ("height[-2,0]", 0.),
        ("lower.kind[1,0] == ice and lower.kind[1,0] in wet", 1.),
        ("lower.kind[9,9] == sand", 1.),
        ("kind in wet and tint == gray", 1.),
        ("all(-1,0,1,1,height > 0)", 1.),
        ("any(-1,0,1,0,height == 4)", 0.),
        ("run(1,0,height > 0,8)", 1.),
        ("count(wells) + near(wells,1) + dx - dy + rate", 6.),
        ("if(1, sin(90) + floor(hypot(3,4)), 99)", 6.),
        ("smoothstep(0,1,0.5)", 0.5),
    ] {
        assert_eq!(eval(s), v, "{s}");
    }
    assert!(matches!(n.grid(Some(0), "reserved"), Ok(Grid::Mask(_))));
}
#[test]
fn addressed_draws_are_repeatable() {
    let n = names();
    let l = Layers::new(&n, 2, 2);
    let e = Env {
        names: &n,
        w: 2,
        h: 2,
        band: 0,
        seed: 99,
        stream: 110,
        params: &[1.],
    };
    for source in ["rand()", "rand(7)", "hash(2,3)"] {
        let compile = || {
            Expr::compile(
                source,
                &n,
                &Scope {
                    level: Some(0),
                    locals: &[],
                },
            )
            .unwrap()
        };
        let c = Cell::new(&l, &e, 0, 1, 1);
        let a = compile().eval(&c);
        assert_eq!(a, compile().eval(&c));
        assert_ne!(a, compile().eval(&Cell { x: 2, ..c }));
        assert_ne!(
            a,
            compile().eval(&Cell {
                env: &Env { stream: 111, ..e },
                ..c
            })
        );
        if source.starts_with("hash") {
            assert_eq!(a.fract(), 0.);
        } else {
            assert!((0.0..1.0).contains(&a));
        }
    }
}
#[test]
fn bad_names_have_specific_errors() {
    let n = names();
    for (s, msg) in [
        ("oops", "unknown name 'oops'"),
        ("oops[1,0]", "unknown layer 'oops'"),
        ("bog.kind", "unknown level 'bog'"),
        ("lower.fog", "unknown layer 'lower.fog'"),
        ("kind == ice", "unknown kind on level 'upper' 'ice'"),
        ("tint == pink", "unknown tag value 'pink'"),
        ("kind in fog", "unknown set 'fog'"),
        ("near(fog,2)", "unknown site list 'fog'"),
        ("count(fog)", "unknown site list or counter 'fog'"),
        ("fog()", "unknown function 'fog'"),
    ] {
        assert_eq!(
            Expr::compile(
                s,
                &n,
                &Scope {
                    level: Some(0),
                    locals: &[]
                }
            )
            .unwrap_err(),
            msg
        );
    }
}

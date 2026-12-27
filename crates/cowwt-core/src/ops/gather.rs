//! 五步里反复进行的那一段：决定、细看、采集、合成，直到得出结论。
//!
//! `add`、`fill` 与热基线的重建都经过这里，区别只有意图，以及怎样采集与合成。

use crate::capture::Copy;
use crate::facts::Table;
use anyhow::Result;
use cowwt_decide::{Decision, Held, Intent, Step};

/// 一种目标怎样采集与合成。`Part` 是每份副本各自的私有目录等。
pub(super) trait Maker {
    type Part;

    /// 采集 `source`，这是第 `nth` 份副本。
    fn capture(&mut self, table: &Table, source: usize, nth: usize) -> Result<(Copy, Self::Part)>;

    /// 采集之后、重新决定之前，补上还不知道的 `fit`。`short` 表示采集结果与观察时不同。
    fn judge(&mut self, table: &mut Table, short: bool) -> Result<()>;

    /// 合成第 `nth` 份副本，返回没能备好的缓存。
    fn compose(
        &mut self,
        table: &mut Table,
        copy: &mut Copy,
        part: &mut Self::Part,
        nth: usize,
    ) -> Result<Vec<String>>;
}

/// 最后采用的副本。
pub(super) struct Made<P> {
    pub nth: usize,
    pub source: usize,
    pub copy: Copy,
    pub held: Held,
    pub part: P,
}

struct Draft<P> {
    copy: Copy,
    part: P,
    is_composed: bool,
}

/// 得到采用的副本；不做时为 `None`，原因在决定里。没有采用的副本随即丢弃。
pub(super) fn gather<M: Maker>(
    table: &mut Table,
    intent: Intent,
    maker: &mut M,
) -> Result<(Decision, Option<Made<M::Part>>)> {
    let mut held: Vec<Held> = Vec::new();
    let mut drafts: Vec<Draft<M::Part>> = Vec::new();
    loop {
        let made = table.decide(intent, &held);
        match made.step {
            Step::Look(ref sources) => table.look(sources)?,
            Step::Capture(source) => {
                let (copy, part) = maker.capture(table, source, drafts.len())?;
                held.push(table.learn(source, &copy)?);
                let short = copy.is_short();
                drafts.push(Draft {
                    copy,
                    part,
                    is_composed: false,
                });
                if short {
                    table.observe_again()?;
                }
                maker.judge(table, short)?;
            }
            Step::Use(nth) if !drafts[nth].is_composed => {
                let draft = &mut drafts[nth];
                draft.is_composed = true;
                let dropped = maker.compose(table, &mut draft.copy, &mut draft.part, nth)?;
                for (brought, name) in held[nth].brought.iter_mut().zip(&table.caches) {
                    *brought &= !dropped.contains(name);
                }
            }
            Step::Use(nth) => {
                let draft = drafts.remove(nth);
                let held = held.swap_remove(nth);
                let used = Made {
                    nth,
                    source: held.source,
                    copy: draft.copy,
                    held,
                    part: draft.part,
                };
                return Ok((made, Some(used)));
            }
            Step::Stop(_) => return Ok((made, None)),
        }
    }
}

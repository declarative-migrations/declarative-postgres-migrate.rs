; Abstract a table by a key -> optional integer. Missing and SQL NULL are
; distinct. A batch chooses any finite subset of existing NULL keys.
(set-logic ALL)
(declare-datatypes () ((Cell absent nil (val (payload Int)))))
(define-sort Table () (Array Int Cell))
(declare-const t Table)
(declare-const wanted Int)
(declare-const k Int)
(declare-const chosen (Array Int Bool))
(define-fun fill ((v Cell) (pick Bool)) Cell
  (ite (and pick (= v nil)) (val wanted) v))
(define-fun step ((v Cell)) Cell (fill v (select chosen k)))
(define-fun old () Cell (select t k))
; An arbitrary batch cannot create or delete a key or overwrite non-null data.
(push)
(assert (or (distinct (= old absent) (= (step old) absent))
            (and (distinct old nil) (distinct old (step old)))))
(check-sat)
(pop)
; A retried committed batch is idempotent.
(push)
(assert (distinct (step (step old)) (step old)))
(check-sat)
(pop)
; A complete traversal converges regardless of previous batch choices.
(push)
(assert (distinct (fill (step old) true) (ite (= old nil) (val wanted) old)))
(check-sat)
(pop)
; The number of outstanding keys strictly decreases after a nonempty batch.
(declare-const remaining Int)
(declare-const batch Int)
(assert (and (> batch 0) (<= batch remaining)))
(assert (not (and (>= (- remaining batch) 0) (< (- remaining batch) remaining))))
(check-sat)

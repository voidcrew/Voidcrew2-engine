/mob/pronoun_subject
	name = "hero"

/datum/pronoun_datum
	var/gender = FEMALE

/proc/pronouns(g)
	var/mob/pronoun_subject/m = new
	m.gender = g
	return "[m] waves \his hand and \he smiles at \himself. \He|\His|\hers|\Hers|\him|\herself|\She|\she"

// @cov ref:/atom/var/gender
/proc/t1()
	return pronouns(FEMALE)

// @cov ref:/atom/var/gender
/proc/t2()
	return pronouns(MALE)

// @cov ref:/atom/var/gender
/proc/t3()
	return pronouns(PLURAL)

// @cov ref:/atom/var/gender
/proc/t4()
	return pronouns(NEUTER)

// @cov ref:/atom/var/gender
/proc/t5()
	var/mob/pronoun_subject/a = new
	a.gender = MALE
	var/datum/pronoun_datum/b = new
	return "[a]:\his|[b]:\he|[3]:\he|["q"]:\his|[null]:\hers"

// @cov ref:/atom/var/gender
/proc/t6()
	var/datum/pronoun_datum/d = new
	return "[3]:\he|[d]:\hers|[null]:\Hers"


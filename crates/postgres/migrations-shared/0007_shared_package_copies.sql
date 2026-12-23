-- Packages that tenants share, from any source.
--
-- A tenant reads the shared rows of a package only when it has the package. Before, it read the
-- shared rows of every package, and a shared package was one of the release's. Now a package that a
-- tenant installs is shared too, so its content stays hidden from the other tenants. The catalog
-- that tenants share reads as instance 0 and still reads every shared row.
--
-- One version of a package can have several shared copies, one for each content digest. Before,
-- the first copy of a version kept the place, and a tenant with other content stored a copy of its
-- own and compiled a catalog of its own.
--
-- FROZEN once released, like the migrations before it.

DROP POLICY shared_rows_are_read ON structure_definitions;
CREATE POLICY shared_rows_are_read ON structure_definitions FOR SELECT
    USING (instance_id = (SELECT refhir_tenant())
        OR (instance_id = 0 AND package_id IN
            (SELECT package_id FROM tenant_packages WHERE instance_id = (SELECT refhir_tenant()))));

DROP POLICY shared_rows_are_read ON terminology;
CREATE POLICY shared_rows_are_read ON terminology FOR SELECT
    USING (instance_id = (SELECT refhir_tenant())
        OR (instance_id = 0 AND package_id IN
            (SELECT package_id FROM tenant_packages WHERE instance_id = (SELECT refhir_tenant()))));

DROP POLICY shared_rows_are_read ON base_search_parameters;
CREATE POLICY shared_rows_are_read ON base_search_parameters FOR SELECT
    USING ((SELECT refhir_tenant()) = 0 OR package_id IN
        (SELECT package_id FROM tenant_packages WHERE instance_id = (SELECT refhir_tenant())));

DROP POLICY shared_rows_are_read ON base_expansions;
CREATE POLICY shared_rows_are_read ON base_expansions FOR SELECT
    USING ((SELECT refhir_tenant()) = 0 OR package_id IN
        (SELECT package_id FROM tenant_packages WHERE instance_id = (SELECT refhir_tenant())));

ALTER TABLE packages DROP CONSTRAINT packages_instance_id_name_version_key;
CREATE UNIQUE INDEX packages_own_version ON packages (instance_id, name, version)
    WHERE instance_id <> 0;
CREATE UNIQUE INDEX packages_shared_copy ON packages (name, version, digest)
    WHERE instance_id = 0;

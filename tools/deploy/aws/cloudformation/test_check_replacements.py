import importlib.util
import pathlib
import unittest

spec = importlib.util.spec_from_file_location(
    "check_replacements", pathlib.Path(__file__).with_name("check-replacements.py")
)
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


def change(logical, kind, action="Modify", replacement="False"):
    return {
        "ResourceChange": {
            "LogicalResourceId": logical,
            "ResourceType": kind,
            "Action": action,
            "Replacement": replacement,
        }
    }


class CheckReplacements(unittest.TestCase):
    def test_refuses_moving_the_cluster_subnets(self):
        # What #548 would have done to a stack launched on #545 with PrivateLink.
        refused, _ = check.problems(
            {
                "Changes": [
                    change("SubnetA", "AWS::EC2::Subnet", replacement="True"),
                    change("PrivateSubnetB", "AWS::EC2::Subnet", replacement="True"),
                    change("SubnetARoutes", "AWS::EC2::SubnetRouteTableAssociation", replacement="True"),
                ]
            }
        )
        self.assertEqual(
            refused,
            ["SubnetA (AWS::EC2::Subnet) would be replaced", "PrivateSubnetB (AWS::EC2::Subnet) would be replaced"],
        )

    def test_refuses_deleting_the_memory(self):
        refused, _ = check.problems({"Changes": [change("Bucket", "AWS::S3::Bucket", action="Remove")]})
        self.assertEqual(refused, ["Bucket (AWS::S3::Bucket) would be deleted"])

    def test_allows_adds_modifies_and_replacing_what_is_rebuilt(self):
        refused, maybe = check.problems(
            {
                "Changes": [
                    change("EndpointSubnetA", "AWS::EC2::Subnet", action="Add", replacement="None"),
                    change("Cluster", "AWS::EKS::Cluster"),
                    change("BootstrapFunction", "AWS::Lambda::Function", replacement="True"),
                    change("Distribution", "AWS::CloudFront::Distribution", replacement="Conditional"),
                ]
            }
        )
        self.assertEqual(refused, [])
        self.assertEqual(maybe, ["Distribution (AWS::CloudFront::Distribution) may be replaced"])


if __name__ == "__main__":
    unittest.main()

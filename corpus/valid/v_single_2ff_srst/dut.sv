module v_single_2ff_srst (
    input  logic clk_a,
    input  logic clk_b,
    input  logic srst_a_n,
    input  logic srst_b_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q;
    always_ff @(posedge clk_a) begin
        if (!srst_a_n) src_q <= 1'b0;
        else           src_q <= d_in;
    end

    logic sync1, sync2;
    always_ff @(posedge clk_b) begin
        if (!srst_b_n) begin
            sync1 <= 1'b0;
            sync2 <= 1'b0;
        end else begin
            sync1 <= src_q;
            sync2 <= sync1;
        end
    end
    assign q_out = sync2;
endmodule
